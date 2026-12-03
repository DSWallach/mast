# Managers create projects and Managers; reparent chats; admin ownership changes with approval

Design note. Base: origin/swarm-fix de00b8b7a. Read from code; nothing run.

## What exists today
- `work_outline_admin` already accepts a Manager (scope = its project) and has `project` / `convert_to_project` / `destination` steps, checked by `check_manager_scope` (admin_tool.rs). So "turn an item in scope into a project" is mostly there. Gap: the step is `strict` on the project root only, and there is no way to follow it with a Manager.
- `adopt_manager_chat` (manager_controls.rs) already takes `Actor::Chat(caller)` and enforces "caller is the Manager of a strictly enclosing project". No agent tool or admin step reaches it, and it refuses any chat with a parent (`NotOrdinary`), which is exactly the chat a Manager would create.
- `create_chat` (agent_tools.rs ~4498) refuses any `standingRole` except `lead`.
- `parentChatId` is written only at create time and by `hand_off_chat_children`. There is no reparent operation.
- Bulk approval: `open_bulk_approval` makes an `Approve` user action request and the batch reruns with a `confirmToken` once the *user* (not an agent) resolves it `approved`.

## 1. Data model
No new stored fields.
- Registry: `RegistryDoc::set_chat_parent(chat_id, new_parent: Option<&str>)` writes `parentChatId` (Update op). Pure, no policy. `Workspace::chat_parent_cycle(chat, new_parent)` walks the new parent's chain (bounded by chat count, like `hand_off_chat_children`) and reports a cycle.
- A reparent records provenance on the chat row: `reparentedBy {actorChatId|user, fromParentChatId, at, approvalRequestId?}` (last change only; the audit trail is the outline's Recent Changes line). Used for replay by `operationId`.
- Manager slot adoption of a chat that has a parent: `adopt_manager_chat` drops the `parent_chat_id.is_some()` refusal **only** when the parent is the acting Manager (see 2). Otherwise it stays `NotOrdinary`.

## 2. Permission checks
| Actor | Create project | Start Manager | Adopt Manager | Reparent | Ownership change anywhere |
|---|---|---|---|---|---|
| User (UI) | yes | yes | yes (existing) | any chat in a Space, same project/Space | n/a, is the user |
| Manager of P | items strictly inside P (not P itself) | for a project strictly inside P, vacant slot | chat it created or that is a descendant of it, into a vacant slot strictly inside P | chat and new parent both in P's subtree (chat assigned to an item within P, parent chat the same or the caller) | refused |
| Lead / worker | no | no | no | no | no |
| Admin chat | yes (existing) | existing UI/mast_manage only | existing | any, **always needs David's approval** | with approval |

Rules common to every path: same Space; neither chat archived; the moved chat is not the caller's own ancestor; a chat holding a standing role may be reparented but keeps its slot; one live holder per slot (`adopt_standing_role` owns that); role budget checks stay in the existing launch path. A reparent also moves wake routing and `report_to_parent`, because both read `parentChatId` at call time. Wake routing reads the parent from the chat list the wake service ingests, not at delivery time, so events already held for the old parent would stay with it. Instead `ingest_chats` notices a parent change and moves the events still held for that worker from the old parent to the new one (`WakeCore::retarget_worker_held`, plus the persisted wake store), so every reparent path is covered. Events already queued in a turn or delivered stay with the old parent.

## 3. Tool / RPC surface
- `create_chat`: `standingRole: "manager"` accepted from a Manager caller when `workItemId` is a project strictly inside the caller's project (the project step may come first in a `work_outline_admin` batch). New chat gets `parent = caller` and is placed in the project's Manager slot via the existing `adopt_standing_role`/Lead launch path (`keeps_parent: true`). Other roles stay refused. Schema cost: one enum value, no new tool.
- `work_outline_admin` (Manager and admin) gains two steps, so the Worker catalog stays unchanged:
  - `adopt_manager {projectId, chatId}` calls `adopt_manager_chat` with `Actor::Chat`.
  - `reparent_chat {chatId, parentChatId|null}`. Manager: scope-checked in `check_manager_scope`. Admin: classified as an *ownership change*.
- New RPC `ReparentChat {chatId, parentChatId?, operationId, targetDeviceId?}` → `{parentChatId, replayed}` for the UI. Capability-gated and routed to the chat's host like `AdoptManagerChat`; the arm in `rpc.rs` stays thin, logic in `manager_controls.rs::reparent_chat(actor, p)` (same `Actor` enum).
- Proto: `ReparentChatParams/Reply`, `ReparentRefusal` (NotInScope, Cycle, Archived, OtherSpace, ...; admin approval is the `work_outline_admin` bulk-approval path, not a refusal).

## 4. Cycle detection
`chat_parent_cycle`: starting at `new_parent`, follow `parentChatId`; refuse if `chat_id` is met, if `new_parent == chat_id`, or the walk exceeds the chat count (an existing cycle). Also refuse a new parent that is archived. Checked inside the registry transaction right before the write, so a racing reparent cannot create a loop.

## 5. Admin ownership approval
- In admin mode, any `reparent_chat` step (an admin `adopt_manager` is refused outright; the user adopts from the Details tab) is forced down the approval path regardless of weight or `skip_bulk_confirmation`: `bulk = bulk || has_ownership_step`, and the skip flag is ignored for it.
- The request is the existing `Approve` user action request with text "Approve ownership change: <chat> from <old parent> to <new parent>", preview lines naming both chats' titles and ids. Every chat and new parent must be in the admin grant's Space (refused otherwise), and the request text names the Space. Same `confirmToken` handshake (30 min, one use, tied to the exec key and preview hash).
- Approval counts only when the resolution is `by.kind == User` and outcome `approved`. No policy file, no auto-approve, no Manager approval substitutes. A Manager reaching for an out-of-scope reparent gets `forbidden`, not a request.
- UI-driven reparents are the user acting directly and need no extra approval.

## 6. UI entry points
- Chat context menu (sidebar and chat header): "Move under…" opens a picker of eligible parents (non-archived, same Space and project, excluding the chat's own descendants, computed with the same cycle check). A refusal is shown as a notice ("Could not move the chat: <reason>").
- Project Details tab, Manager row: when the slot is vacant, "Use Existing Chat" already lists ordinary chats; it additionally lists chats the viewer could reparent. No new surface otherwise.
- Follow the mast-ui-render skill for the picker.

## 7. Tests
- doc: `set_chat_parent` writes and replays; `chat_parent_cycle` self, 2-cycle, deep chain, pre-existing cycle terminates.
- engine `manager_controls`: user reparents anywhere in a Space; Manager in-scope ok, out-of-scope refused, cross-Space refused, archived refused, cycle refused; replay by operationId; wakes and `report_to_parent` follow the new parent.
- engine `agent_tools`: `create_chat standingRole manager` ok for ancestor Manager, refused for worker/Lead/same-project Manager/occupied slot; `adopt_manager` step; Lead/worker refused.
- admin_tool: Manager `reparent_chat` scope check; admin `reparent_chat` returns `needsApproval` even with `skip_bulk_confirmation`; applying without approval, after an agent resolve, and after a denied request all fail; after a user approval it applies once and the token is single use.
- proto/rpc: camelCase params, routing and capability test next to `adopt_manager_chat_routes_to_the_chats_host...`.
- UI: render test for the picker (mast-ui-render).
- `cargo nextest run --workspace` (rpc.rs change; stack guard) plus the Worker tool catalog token budget test.

## Overlap with the roles audit (e585c460)
Design leaves hooks for delegated sub-managers: the Manager-creates-Manager check is one function (`manager_may_create_manager_in(caller, project)`) so audit findings on the project Manager slot or Manager→Manager delegation change one place. Will fold the artifact in when forwarded.

## Open questions
None blocking. Assumption to flag: reparent across projects is refused for non-admin actors; admin and UI may cross projects within a Space.

## Roles audit (e585c460) folded in
- B/C tiers, `AdoptManagerChat` and the Manager UI are built on v0.3.1 and are reused as-is. This work only widens who may call `adopt_manager_chat` (a Manager may adopt a chat it parents), adds `standingRole: manager` to `create_chat`, and adds the reparent operation. No second adoption or hand-off path.
- A1 (`ProjectCoordination`, branch work/roles-a1-coordination 8d0c5de70) is **not** reimplemented and not depended on. "Make it a project" here means the existing `isProject` flag (`project` / `convert_to_project` admin steps), which exists on swarm-fix today. If A1 lands later and gates the Manager row/slot behind coordination Off/Manager, `check_manager_launch` and `adopt_manager` must also require coordination = Manager. That is one extra condition in `manager_may_create_manager_in`; flagged for the A1 landing, not stubbed now.
- Sequencing: v0.3.1 lands on main before swarm-fix and swarm-fix will merge origin/v0.3.1 (174 commits) after T5. This branch is rebased onto the new swarm-fix tip before completion, and the engine/proto call sites listed above are re-checked against the v0.3.1 versions of `manager_controls.rs`, `standing_roles.rs` and `admin_tool.rs` then.
