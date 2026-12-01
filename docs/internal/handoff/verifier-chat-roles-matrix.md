# Per-chat role assignment: scope and failure matrix

Item 1f406552 (under W3-T5), branch `work/v030-verifier-chat-roles`, base 3fb295691.
Status: implemented. In the Test columns, "not tested" marks a row that is true by construction but has no test of its own.

## How the role is chosen today

`catalog_role` (`crates/engine/src/agent_tools.rs`, `AgentToolsService::catalog_role`) picks the MCP catalog:

1. Admin or personal assistant: `Admin`.
2. Standing role row: `Manager` or `Lead` (a peer-started Lead too).
3. A chat with a parent: `assigned_catalog_role(chat_task_spec(chat))`.
   `chat_task_spec` reads the `taskSpec` of the **work item** the chat is assigned to.
   `Implementer`/`TestAuthor`/`DocWriter` gives `Worker`, `Reviewer`/`SpecAuditor` gives `Verifier`.
   It needs `required_report`. No spec gives no profile.
4. Otherwise none.

The role is a property of the work item, not the chat. A worker and the reviewer
`review_launch` starts on the same item read the same spec and get the same
catalog. Whether the reviewer gets Verifier tools depends on someone having put a
Reviewer spec on the item. `review_launch` does not do that.

Already in place and reused here:

- `launchRole` on the chat row: snake_case string, `set_chat_launch_role_if_absent`
  (first write wins), read by `WorkspaceHost::chat_launch_role`.
- `CreateChatForWorkItemParams.launch_role` and `LaunchRole`
  (`Worker|Reviewer|Verifier|Lead|Manager|Coordinator|Assistant`), with
  `#[serde(other)] Unknown`. `review_launch` already sets `Reviewer`.
- It is stamped in `work_outline_launch.rs` (`chat_launch_role`, about line 2126).
  Today it only feeds model defaults and model-fit stats. The catalog ignores it.
- Verifier catalog budget and the `peer` refusal (544dde15, d09d85c97).

## Design

The chat's stored `launchRole` becomes the catalog authority for child chats.

Resolution order inside `catalog_role` (steps 1 and 2 unchanged):

| Stored `launchRole` | Result |
|---|---|
| `reviewer`, `verifier` | `Verifier` |
| `worker` | the spec-derived result, unchanged: a stored `worker` never narrows or widens anything, so a Reviewer-spec item still gives `Verifier` |
| absent, `unknown`, `coordinator`, anything unparsed | today's spec-derived result, unchanged |

The result is the narrower of the stored role and the item spec (coordinator decision): `Verifier` if the stored role is reviewer or verifier OR the spec says Reviewer. `is_task_worker_chat` in `sessions.rs` is not changed.

Launch-time stamping so the stored value is complete for new chats:

- `launch_role` named `Reviewer` or `Verifier`: store as named.
- Unnamed or `Unknown` on an item whose spec role is `Reviewer` or `SpecAuditor`: store `Verifier`, so coordinator reviews keep their catalog.
- A hand-off or swap successor whose source has a stored `reviewer` or `verifier`: inherits it. Today `chat_launch_role` only inherits a standing role, so a swapped reviewer would be re-stamped `worker`.

Narrowing only: no path can turn a stored Verifier into a wider role. First write wins.

No new wire fields. `launchRole` already rides the chat row and the launch params.

## Launch paths

| # | Path | Role stored | Catalog |
|---|---|---|---|
| L1 | `review_dispatch.rs::review_launch` (auto-reviewer after a completion report) | `reviewer` (already) | Verifier (new) |
| L2 | `dispatch_spec_audit` / `spec_audit_launch` (`launch_role: None` today) | `verifier` (new, set explicitly) | Verifier |
| L3 | Coordinator `create_chat` on an item with a Reviewer/SpecAuditor spec | `verifier` by launch-time stamping | Verifier, as today |
| L4 | Coordinator `create_chat` on any other item, no role named | `worker` (unchanged) | spec-derived (unchanged) |
| L5 | Coordinator `create_chat` that names a reviewer role (optional new `role` arg, narrowing only: `reviewer` or `verifier`) | as named | Verifier. Approved, narrowing only. `create_chat` takes `role` = `verifier` or `reviewer` (needs `workItemId`, never with `standingRole`), reaches the engine as `launchRole`, and always starts a separate chat. Budget test: `the_create_chat_role_argument_is_one_short_line_and_the_verifier_cannot_create_chats`. Engine refusal of any wider role: `a_coordinator_can_only_narrow_a_child_to_a_review_and_a_replay_keeps_it`. |
| L6 | Worker launched by the work queue or `create_chat` with a worker spec | `worker` | Worker, as today |
| L7 | Hand-off or swap successor of a reviewer or verifier (credit swap, context swap, orchestrator hand-off) | inherited | Verifier |
| L8 | Hand-off successor of a worker | inherited `worker` | Worker, as today |
| L9 | Standing roles, admin, assistant | unchanged | unchanged. Steps 1 and 2 run before the stored role. |
| L10 | User-started chat (no parent) | none | none. The stored role applies only when the chat has a parent, as the spec path does today. |

## Storage and wire compatibility

| Case | Behaviour | Test |
|---|---|---|
| Older stored chat, no `launchRole` | spec-derived result, identical to today | `a_stored_review_role_or_a_reviewer_spec_gives_the_verifier_catalog_and_nothing_widens_it` (the no-stored-role case) |
| Older stored chat with `worker`, item spec Reviewer | stays `Verifier`: the narrower of the two wins, so a stale or wrong `worker` stamp never widens a Reviewer-spec chat | `a_stored_review_role_or_a_reviewer_spec_gives_the_verifier_catalog_and_nothing_widens_it` and the engine test `a_worker_and_its_reviewer_on_one_item_get_different_catalogs_by_the_chats_own_role` (stale-worker after the spec becomes Reviewer) |
| Unknown string in `launchRole` (newer peer, `build_runner`) | treated as absent, spec fallback, no error | `a_stored_review_role_or_a_reviewer_spec_gives_the_verifier_catalog_and_nothing_widens_it` (an unrecognised string) |
| Non-string or null `launchRole` | treated as absent | not tested |
| Newer peer sends `launchRole: "verifier"` to this build | `LaunchRole::Verifier` parses, stored, catalog Verifier | `a_launch_role_is_snake_case_lenient_and_absent_stays_absent` (parsing) and `a_stored_review_role_or_a_reviewer_spec_gives_the_verifier_catalog_and_nothing_widens_it` (catalog) |
| This build sends `launchRole` to an older peer | older peer ignores it and gives the Worker/spec catalog. This is the existing degrade, and it is wider than Verifier. Accepted: no old builds run (memory). Noted, not fixed. | doc note only |
| Wire shape | unchanged: snake_case string on the chat row, `launchRole` camelCase key on params | existing `a_launch_role_is_snake_case_lenient_and_absent_stays_absent` stays green |

## Replay, restart, stale reference, cancellation, hand-off

| Case | Behaviour | Test |
|---|---|---|
| Replay of the same `review_launch` operation | same operation id, same chat id, first-wins write: role unchanged, no second chat | `a_review_launch_interrupted_after_the_stamp_still_holds_its_role_once_replayed` (one chat id across replays) |
| Replay with a different role named (a retry whose params differ) | first stamp wins; the catalog follows the stored value | `a_review_launch_interrupted_after_the_stamp_still_holds_its_role_once_replayed` (a later `worker` claim returns false and changes nothing) |
| Engine restart | role is read from the persisted chat row on every authenticate and call. No cache, nothing to rebuild. | not tested (no workspace-reopen test) |
| Crash between chat creation and the role stamp | confirmed in code: `set_chat_launch_role_if_absent` runs on every launch pass after `ensure_chat`, so a replay writes it when absent. Until then the chat gets the spec-derived role: fail to today's behaviour, not to nothing. | `a_review_launch_interrupted_after_the_stamp_still_holds_its_role_once_replayed` |
| Stale chat reference (chat deleted or archived) | `set_chat_launch_role_if_absent` returns `false` for a missing row; `chat_launch_role` returns `None`; unauthenticated calls stay refused as today | not tested |
| Work item archived or reassigned after launch | the stored role stays on the chat. The spec fallback still returns `None` once the item is archived, as today. A stored `verifier` does not depend on the item. | not tested |
| Cancellation before the chat row exists | nothing stored, nothing to clean up. A cancel after creation leaves the role on the row, harmless. | not tested |
| Reviewer hand-off or swap: successor | inherits `reviewer`/`verifier` from the source chat (L7) | `a_successor_of_a_reviewer_inherits_the_review_role_and_one_of_a_worker_does_not` |
| Chain of two hand-offs | still inherited, since each successor carries its source's stored value | not tested (only one hop) |
| Source has no stored role (older chat) | successor gets today's default, then the spec fallback. A pre-change reviewer therefore degrades to today's behaviour. | not tested |
| Worker and reviewer on the same item | worker reads `worker`, reviewer reads `reviewer`: different catalogs | `a_worker_and_its_reviewer_on_one_item_get_different_catalogs_by_the_chats_own_role` |
| Unstamped (or stale `worker`) reviewer on a Worker item | keeps the Worker catalog, so the older `is_reviewer_for` guard still refuses its `set_status` | `an_unstamped_reviewer_on_a_worker_item_is_still_stopped_by_the_reviewer_guard` |

## Unknown or missing role

| Input | Result |
|---|---|
| `launch_role` absent and no parent chat | no role stored, no profile (user start) |
| `launch_role` absent, parent present, item spec not Reviewer | `worker` stored, spec-derived catalog (today) |
| `LaunchRole::Unknown` | same as absent |
| `LaunchRole::Verifier` or `Reviewer` with no parent chat | not stored as a catalog role (the parent check applies at read time), so no Verifier profile for a parentless chat |
| Stored `lead`, `manager`, `coordinator`, `assistant` on a chat with no standing row | ignored by the catalog (only standing rows grant those profiles); spec fallback |
| Stored role cannot be read (workspace error) | `None`, same as the unreadable-spec path today. The call is then refused by `require_listed_tool` only if the tool is outside the default set. No Verifier tool is ever granted on a read failure. |

## Verifier behaviour that must still hold

| Check | Test |
|---|---|
| Verifier catalog stays inside the 2_600 budget | existing jsonrpc budget test |
| `peer` argument hidden and refused for Verifier | existing `only_a_verifier_loses_the_peer_argument`, `a_verifier_cannot_route_a_call_to_a_peer` |
| A Verifier launched through L1 sees exactly `VERIFIER_TOOL_NAMES` and is refused Worker-only tools such as `swap_worker`/`directive_*` | `a_worker_and_its_reviewer_on_one_item_get_different_catalogs_by_the_chats_own_role` (engine test through the tool-call path) |
| A Verifier starts no builds (agent_tools.rs reviewed-item branch) | existing coverage, re-run |

## Files expected to change

- `crates/engine/src/agent_tools.rs`: `catalog_role` and a small helper that maps the stored string to a profile.
- `crates/engine/src/work_outline_launch.rs`: `chat_launch_role` (inherit from the hand-off source) and launch-time Verifier stamping.
- `crates/engine/src/review_dispatch.rs`: `spec_audit_launch` names `Verifier`.
- `crates/engine/src/sessions.rs`: `is_task_worker_chat` should not treat a stored-Verifier chat as a worker (the P12 child-environment scrub flag).
- Tests next to each, plus `crates/engine/tests/agent_tools.rs`.
- Only if L5 is approved: `crates/mcp/src/tools/tool_catalog.rs` and the create_chat args.

Not touched: `model_defaults.rs` role windows (W5-T12d) and the recommendations engine (W5-T12c). `model_defaults::launch_role` is read-only here. If it must change, I ask through the coordinator first.

## Questions for the coordinator

Both answered by the coordinator: L5 is in, narrowing only; the catalog takes the narrower of the stored role and the item spec.
