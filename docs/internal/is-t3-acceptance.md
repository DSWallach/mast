# IS-T3 acceptance page: directives UI (Needs You card, diff view, item section, hand-off dialog, timers)

Status: **DRAFT rev 2, awaiting the independent reviewer.** Rev 2 answers the coordinator's calls on Q1 to Q6 (section 17) and lays S3 to S6 out from the mockup (new section 4a). No production code exists yet and none is written until section 18 reads AGREED.

Item: Mast work item `39054c07` (Rev 7 section 9.8, the IS-T3 row and the notes under it). Coordinator: `58db2c4a`. Design inputs, all read in full: `instruction-supersession-design-20261129.md` (sections 3, 4.3, 5, 7.6, 8 IS-T3, 9, 11), `MACBOOK-ADDENDUM-20261129-instruction-supersession.md`, `docs/internal/directives.md`, `docs/internal/is-t4-acceptance-matrix.md` (D7, D9, D10, D11 with R3 and R13, A5, A6, A9, P3, P4, P6), and `docs/internal/w5-t12b-acceptance.md` for the item-page conventions. The mockup (`mast-artifact:5dbdb035…`, fragment `5dbdb035-handoff-directives-mockup.fragment.html`) and the laptop copy of the design (`4b7cfc4e…`) were supplied by the coordinator in `~/Work/claude/scratch/`; the design copy differs from the one beside the plan only by a two-line decision header. They were not in the Mac's artifact store (friction filed). Section 4a lists what the mockup shows, what this page takes from it, and the few places the data model forces a deviation. Words that say "must" are acceptance criteria.

Base: branch `work/v030-is-t3`, created from `5fc279961` (IS-T4, which contains IS-T2 at `56d0c3b79`) with W5-T12b `c4f54e4dc` merged by merge commit `7976fdc35`. The merge had no conflicts: the two sides touch disjoint files. No Cargo on this Mac; Fedora runs everything later (section 16).

## 1. Scope and slices

Scope is exactly Rev 7: one Needs You card per project, a diff view, a `directives` section on `detail_section`, an inline diff in the hand-off dialog, timers (24 hour auto-confirm, 7 day unreviewed expiry), reuse of the P5 Needs You path, the optional per-project "always accept changes citing David" setting, plus the IS-T4 UI hand-over (copy state, `conflictPairs`, "Import N directives", the three user RPCs). Ordered commits on `work/v030-is-t3`; each slice builds and has its tests before the next starts.

| Slice | Content | Needs Fedora |
|---|---|---|
| S1 | Engine: card reconciler, keyed notices, 24 hour and 7 day timers, `SetDirectiveAutoAccept`, `approvedBase` on `ListDirectivesReply` (proto and doc additive) | unit tests, workspace gate at integration |
| S2 | UI data layer: pure model (`directives_model.rs`) and the per-Space store | unit tests |
| S3 | `directives` section on the item page and the Space root page | unit tests, light preview |
| S4 | Needs You card, reusing `required_actions_view.rs`, with the notifier throttle | unit tests, light preview |
| S5 | Diff view (modal) | unit tests, light preview |
| S6 | Hand-off dialog inline diff | unit tests, light preview |
| S7 | IS-T4 hand-over: copy state chips, `conflictPairs`, "Import N directives", dismiss copy, dismiss owed update, import trigger | unit tests |
| S8 | ui-driver preset `handoff-directives`, `handoff-directives.yaml`, four preview scenes, docs, changelog | light preview, ui-flow |

Out of scope: any directive creation UI (David states directives in chat; the agent proposes), the ledger, retirement writers, envelope delivery (IS-T1, IS-T2, IS-T4), the Space setting for the auto-confirm window (D2), editing instructions, tool-catalog changes, new RPC method constants.

## 2. What exists and what is missing (read at the merged base)

Exists and is reused unchanged:

- Wire types and RPCs: `DirectiveView` (with `autoConfirmedAt`, `copies[].state`, `rejection`), `DirectiveStatus`, `DirectiveDiff`, `DirectiveSetRevision`, `ReviewDirectivesParams`, `ListDirectivesReply { directives, conflictPairs }`, `GetDirectiveSet`, `CompareDirectiveSets`, `DismissDirectiveCopy`, `DismissOwedUpdate`, `ImportDirectives`, and capabilities `directive-ledger-v1`, `directive-retire-v1`. Nothing in `crates/ui` uses them yet; the only reference is `chat_host_reads_directives` (`shell/instructions_ui.rs:160`).
- Status is **derived at read time** (`resolve_directives`): a `userMessage`-sourced row reads provisional and then confirmed at `created_at + AUTO_CONFIRM_MS` (24 hours); any other unreviewed row reads `Rejected(unreviewed)` at `created_at + UNREVIEWED_EXPIRY_MS` (7 days). No background writer exists, and none may be added for the status itself.
- `review_directives` is atomic, user-only, state-based (repeat approve or reject is a silent skip), and approve beats reject. An approve on a `Rejected(unreviewed)` row is allowed and resurrects it. A reject on an approved row is refused ("retire it instead"). A reject after auto-confirm is accepted because auto-confirm writes no approval. Approving, editing or retiring a superseded, expired or not-in-force row is `Invalid`. `reviewId` is provenance only and is not validated. At most 64 decisions per call.
- The Needs You machinery: `RequiredActionsList`, `needs_you_count`, `UserActionNotifier` (once per request id, Fyi never banners), `status_light`, `OperationSlot`, `UpdateUserActionRequest` (in place, system actor may change content), dedupe fold by `(work item, dedupeKey)`, and `resolve_user_action_request` (monotone, a second resolve writes nothing, a system actor may resolve with an outcome and no `via`).
- The level-triggered reconcile loop pattern of IS-T4 (`directives/retire.rs`: startup, registry change with a 2 second debounce, 5 minute tick, single-flight).

Missing, found by reading (the design assumed some of them existed in IS-T2):

| # | Gap | Resolution |
|---|---|---|
| G1 | **No engine code raises the per-project review card.** A search for `directive_review_id`, `directives:` and `reviewId` finds nothing outside the overflow notice (`directives-overflow:<project>`, `render.rs:150`). | S1 adds `directives/card.rs` (D1) |
| G2 | **No Notice at auto-confirm or at unreviewed lapse.** The resolver only changes what a read returns. | S1 keyed notices (D3) |
| G3 | **No per-project "always accept" rule and no Space setting.** | D2, D4 |
| G4 | **Nothing returns the last approved revision.** `compare` defaults its base to the latest recorded revision of any kind, hand-offs record `approved: false`, and `GetDirectiveSet` returns only the latest revision. Two unapproved hand-offs would show an empty combined diff. | `approvedBase` on `ListDirectivesReply` (D5) |
| G5 | **The snapshot does not carry directives**, so a directive-only registry change does not re-emit the work-outline stream. | The card is a request, so it re-emits when it changes; other surfaces reload at defined moments (section 6) |
| G6 | **ui-driver cannot seed provisional or proposed rows**: its materializer sends user-actor mutations, and a user-actor `proposeDirective` is approved at creation. | The preset seeds through `EngineCore` with agent and system actors (section 14) |

## 3. Decisions

- **D1. The card is an engine-written Required Action, per the design, kept level-triggered.** It is not a UI-derived list. Reasons: it syncs to every device, it already has badge, count, history and notification behaviour, and a UI-only card could not exist on a device nobody has open. The card is a pointer plus counts. **The ledger is the truth:** every row, label, text and timer the UI draws comes from `ListDirectives`, never from the card's fields. A stale card can therefore never show a stale rule.
  - Key `directives:<projectItemId>`, `work_item_id` the project, origin System, kind `Review`, priority `Fyi` when every pending row is user-cited and `Normal` otherwise, **never `Blocking`**. Title: `Hand-off contents: <project>`, or `Import N directives: <project>` when every pending row has an `import` source. Facts (at most 8): `New`, `Dropped`, `Changed`, `Agent proposals`, and `Auto-confirms` (the earliest, as a local clock string).
  - A **pending row** of a project's set is a row whose status is provisional or proposed (not yet reviewed, not lapsed). The set is the Space-root directives plus the project's own, as `in_project_set` defines it, so a Space-root pending row appears in every project's card and reviewing it once clears them all.
  - **Reconcile**, per Space and project (archived projects skipped): no pending rows and an open card: resolve it as the system actor (outcome `done`, note "No pending directive changes", no `via`). Pending rows and an open card: `UpdateUserActionRequest` only when the content hash of `(text, facts, priority)` changed. Pending rows and no open card: create one only if no card for the key has ever existed or a pending row was **created after the latest card's `resolution.at`**. Rows older than the last resolution never re-raise a card, so a card closed by an old client does not reappear.
  - **Deterministic ids.** Create op id is the hash of `("directive-card", space, project, previous card id or "none")`; update op id is the hash of `(card id, content hash)`; resolve is monotone. A retry, a restart or a second device computes the same ids, so it converges on one row (the dedupe fold covers any remainder).
- **D2. The auto-confirm window stays a constant (24 hours); there is no Space setting.** The Rev 7 scope lists only the per-project rule. Status is derived on every device from one constant, so a per-Space window would make devices disagree about what is in force unless the setting also synced and entered the resolver, which changes IS-T1. The design's "Space setting for the window" is recorded as dropped (Q2).
- **D3. Notices are keyed per project and updated in place, not one per directive.** `directive-autoconfirm:<projectItemId>` ("D-21, D-22 confirmed themselves after 24 hours") and `directive-lapsed:<projectItemId>` ("2 proposed directives lapsed unreviewed: D-12, D-13"), kind `Notice`, priority `Fyi`, at most 5 labels then "and N more". They follow D1's reconcile rules (update while open, a new notice only for an event after the last resolution, deterministic ids). A user-confirmed or user-rejected row never produces one.
- **D4. The per-project rule is `SetDirectiveAutoAccept { workItemId, enabled, operationId }`**, a new boxed `WorkOutlineMutation` variant plus one additive field on the project's view, mirroring `SetManagerReadOnly` (user action only, same authorization, same storage pattern). **It never writes an approval.** The resolver stays as is and only the user can approve, so the rule is defined as: while enabled for a project, **user-cited rows raise no card and no auto-confirm notice**, they stay provisional and in force and confirm by the clock. Agent-only and import rows are unaffected. The design's "same model as `propose_approval_rule`" is not used: that model matches tool calls. A peer that predates the op answers a recognizable error, and the UI shows "Update Mast on that device" (Q3).
- **D5. `ListDirectivesReply` gains `approvedBase: Option<{ revisionId, generation, approvedAt }>`**, the latest revision of the requested project whose `approved_at` is set, additive and read-only. The UI passes it as `baseRevisionId` to `CompareDirectiveSets`. When it is absent the UI omits the base (engine default: latest recorded revision, or the empty set). Approved revisions are written by the UI as the **user** (the only actor allowed, `directives.md`): after an accept leaves no pending rows, `RecordDirectiveSetRevision { approved: true }` with op id = hash(project, `currentHash`), skipped when `currentHash` already equals the approved base. Best effort: if it never lands, the next diff is wider than needed, never wrong.
- **D6. Accept all and Accept David's only send explicit decision ids, not `acceptAll`.** The user must accept exactly the rows they saw. A row that changed meanwhile makes the atomic batch fail with `Invalid` or `NotFound`, nothing applies, and the UI reloads and says "N rows changed. Review again." More than 64 rows go in chunks of 64, each idempotent. Accept David's only sends approve for the provisional rows only. One call is one review, as the design requires.
- **D7. The hand-off dialog review is best effort and never blocks the hand-off.** Confirm order: review (awaited), then `hand_off_orchestrator`. Any review error is reported in the completion notice and the hand-off proceeds, because hand-offs never wait on review (design 4.2). Review first so IS-T2 renders the successor's prompt from the accepted set.
- **D8. "Undo replacement" is shown only while the replacer is provisional or auto-confirmed**, and it is a reject, which puts the replaced rows back in force. For an approved replacer the resolver keeps its targets retired even after `retire`, so no honest undo exists and none is offered; the row says "Replaced by D-n" and nothing more.
- **D9. Per-device notification throttle, in memory.** `UserActionNotifier` suppresses a second banner or sound for a `directives:` request of the same project within 4 hours of the last one. Updates to an open card never re-notify (same request id). A restart can notify once early. Badge and counts are never throttled.
- **D10. Space-root page.** The `directives` section also appears on the Space root page (it lists the Space-root rows, no card, no setting). A Space-root pending row in a Space with no project gets no card (documented residual).

## 4. Surfaces, data and actions

Reads use `WorkOutlineActions.call(method, params, decode)` (retry with the same operation id, `WorkOutlineError::from_wire_message`). Writes use `.mutate()` or the RPC wrappers. Every directive call carries `targetDeviceId` when the surface belongs to a peer-hosted project, as the other directive RPCs forward.

| Surface | Module (new in bold) | Reads | Actions |
|---|---|---|---|
| Directive model and store | **`work_outline/directives_model.rs`** (pure), **`work_outline/directives_store.rs`** | `ListDirectives { spaceId, workItemId: <project>, status: all }` (views, `conflictPairs`, `approvedBase`); `GetDirectiveSet` for the generation label | none; owns reload, generation guard, deadline timer |
| Item page section | **`work_outline/details_directives.rs`**; registry in `section_state.rs`; chips in `section_summaries.rs`; one `section(...)` call in `details_panel.rs` after `render_instructions_section` | store | row ✓ / Edit / ✗ / Retire / Undo replacement (`ReviewDirectives`), `SetDirectiveAutoAccept`, "Open diff", "Scan for directives" (`ImportDirectives`) |
| Needs You card | **`work_outline/directive_card.rs`**, called from `required_actions_view.rs::render_row`; classification in `required_actions.rs::row_for` | the card request (counts, priority); rows from the store | Accept all, Accept David's only, row ✓ / Edit / ✗, Review later (closes the expansion, writes nothing), Open diff. No Dismiss, no Approve or Decline on this card |
| Diff view | **`work_outline/directive_diff.rs`**, a `WorkOutlineModal` variant opened through `shell/work_outline_ui.rs` | `CompareDirectiveSets { spaceId, projectItemId, baseRevisionId: approvedBase }` plus the store for text, copies and `conflictPairs` | same row actions, "Which holds?" choices, dismiss copy, dismiss owed update |
| Hand-off dialog | **`shell/hand_off_directives.rs`**, one child inserted in `hand_off_ui.rs::hand_off_card` above the summary field | `CompareDirectiveSets` for the chat's project, store for text | the "Accept all" checkbox, then `ReviewDirectives` before `hand_off_orchestrator` (D7) |
| Notifier | `required_actions.rs::UserActionNotifier` | requests | the 4 hour throttle (D9) |
| IS-T4 | inside the section, the diff view and the card | `DirectiveCopy.state`, `.retirement`, `conflictPairs` | `DismissDirectiveCopy { copyId, reason, operationId }`, `DismissOwedUpdate { spaceId, projectItemId, docId, key }` with `targetDeviceId` = the hosting device, `ImportDirectives { spaceId, projectItemId }` with `targetDeviceId` = the device to scan |

**Row actions by state** (the UI offers only what the engine accepts):

| Row state | Offered | Call |
|---|---|---|
| provisional (user-cited, in force) | ✓ confirm, Edit, ✗ undo | approve / edit (text, keeps `supersedes`) / reject |
| proposed (agent or import, not in force) | ✓, Edit, ✗ | approve / edit / reject |
| active, approved | Edit, Retire | edit / retire |
| confirmed by the clock (`autoConfirmedAt`) | ✗ undo | reject (allowed, D8) |
| lapsed (`Rejected` with reason `unreviewed`) | "Accept anyway" | approve (resurrects) |
| dropped row (superseded, in the card or diff) with a **pending replacer** | ✓ and Undo, acting on the replacer: ✓ approves it, Undo rejects it (D8) | approve / reject of the replacer's id |
| superseded by an approved replacer, expired (by condition or time), rejected by a person | none | |
| source `instruction` | label "already an instruction" (IS-T4 D7 residual) beside the above | |

**Edit** opens an inline field, 400 characters, Save and Cancel. Save sends one `edit` decision. Cancel writes nothing.

**Conflict pairs** (IS-T4 D7, A5), shown as "Which holds?" in the diff view and card, with the two texts and locators. Choose a side that has a `directiveId`: approve it, with `supersedes: [other id]` when the other side also has one. Choose a side that has no id (a live instruction or a memory file): reject the other side if it is a pending row; otherwise show "Edit it in Instructions" and write nothing. Dismissing the pair hides it for the session only (nothing stores it).

**Import card.** "Scan for directives" (section empty state, and a button on the Space root section) calls `ImportDirectives` addressed to this device and shows "Found N". The scanner writes `proposed` rows as the system actor, so the reconcile raises the ordinary project card, titled `Import N directives: <project>`. Accept all there approves them as a user. Re-scan is idempotent (IS-T4 A6).

**Copy state chips** (from `DirectiveCopy.state`, section 5 of the diff view): `retired` "retired", `pending` "pending on <device>", `owed` "doc owes an update" with **Dismiss**, `refused` "refused: <reason>", `missing`, `unrelated`, `changedDuringWrite` "changed while writing, will retry", `editedSinceRetire` "edited since", `orphanedDevice` "device not paired" with **Dismiss**, `overCap` "N more not processed" with **Dismiss**, `dismissed`, `unsupportedKind`. A peer without `directive-retire-v1` shows "peer cannot retire". An instruction copy shows "proposal pending in Proposed instructions" (the P5 group), never a second approve button.

## 4a. Layout, from the mockup

Panels are 740 px wide inside a 760 px design width; the diff view is a 760 px modal. Chips use the mockup's tones: new blue, dropped red, changed amber, carried and counts dim; status dots green (in force), amber (provisional), grey (not in force). Sizes and spacing follow the existing outline components, not the mockup's CSS.

**Needs You card.**
- Header: crumbs `Needs you · Review · <project>`; title `Hand-off contents: generation B → L` (B is `approvedBase.generation`, L the latest recorded generation; plain `Hand-off contents` when there is no `approvedBase`; `Import N directives` when every pending row is an `import` row); chips `N new`, `N dropped`, `N changed`, `N carried`, and on the right `K hand-offs merged` where K = L − B when K > 1.
- Facts strip: `David-cited changes auto-confirm in <earliest>` (only while a provisional row exists) and `Agent proposals are not in force until accepted` (only while a proposed row exists).
- Groups in order **New**, **Dropped**, **Changed**, each a list of rows: mono id (`D-21`), text (replaced wording struck through, with `→ superseded by D-3 "…"` on dropped rows), then meta chips: kind, topic (mono), state (`in force · provisional`, `proposed · not in force`, `superseded`, `expired`), source (`David · <date time>` for a verified user message, the chat's short title for an agent row with `(no David message)`, `import` for scanner rows), `N copies to retire` from `copies`, and the timer chip (section 6). Row buttons on the right per the table in section 4.
- Footer: **Accept all** (primary), **Accept David's only**, **Open diff**, and **Review later** pushed right.

**Diff view.** Crumbs `<project> · Directives · <base revision> → <current>`; chips `gen B · <holder short title> · approved <date>` and `gen L · now`; a **Show carried (N)** toggle (carried hidden by default). Table, columns ID, "Gen B (approved)", "Gen L (now)", "Copies and what happens": a replaced row shows `D-7 → D-3`; an expired row shows `— expired (<reason>)`; new rows show `—` on the left and `No copies yet` on the right. The copies column lists each copy with its state chip (section 4). A closing note, **What the successor was told**, is **computed from the set**, not stored: "D-3, D-5, D-21 are in force. D-22 is proposed, not in force. Retired: '<old wording>'. Ignore that wording wherever it appears." (in force and provisional rows, proposed rows, up to 10 retired wordings). "Which holds?" pairs and the dismiss buttons sit below the table.

**Item page section `directives`.** Summary chips `N active`, `N provisional`, `N proposed`, and the latest revision id. Body: table with columns ID, Kind, Directive, Source · since, the provisional marker as a chip in the source cell, the first 4 rows with **Show all N**, **Retired (N)** and **Open diff** buttons, and the hint `Undo any change from its row`. Row actions appear on hover or focus, not as a fifth column. The project's auto-accept toggle (D4) is a quiet row under the buttons. The existing `required-actions` section shows the card as one compact line, `Hand-off contents · N to review`, that opens the card; no buttons there.

**Hand-off dialog.** The inline block sits above the summary field: chips (new, dropped, changed), up to 5 changed or new rows in the card's row form without row buttons, **Open diff**, and an `Accept all` checkbox, checked by default. With no change the block is absent.

**Deviations the data model forces** (the reviewer may reject any):

| Mockup shows | This page does | Why |
|---|---|---|
| "Successor Manager 4c1e is already running with the provisional set" | omitted | the shared revision row carries no holder chat (`render.rs`), so the engine cannot say who is running it |
| "2 hand-offs + 1 change merged" | `K hand-offs merged` only | mid-session changes are not counted per generation |
| `6 live workers notified` chip on a row | omitted; the copies chip says `N copies to retire` | live-chat notices are sent, not stored per directive |
| ✓ and Undo on an expired-by-condition row (D-12) | no buttons on that row | there is no replacer to approve or reject, and no op acknowledges an expiry |
| `+ 17 directives` chip on the Instructions section | `instructions_summary` unchanged | its output is pinned by `summary_chips_show_the_counts_listed_in_section_2`; counts live on the Directives section |
| `David · msg 11-29 15:02` | `David · <directive created time>` | a verified source carries ids and an excerpt, not the message time |
| `gen 7 · Manager 99fd · approved …` holder | holder shown only when the revision has `holderChatId` | as above |

## 5. Engine changes (S1)

- `crates/engine/src/directives/card.rs` (new): `reconcile_card_space(space, now_ms)` implementing D1 and D3, with a pure `plan(views, requests, settings, now) -> Vec<Step>` so every case in section 7 is a table test with no clock and no registry. It runs from the existing IS-T4 loop's triggers (one extra call after the retire pass: startup, registry change, tick) and sleeps until `min(next deadline, 5 minutes)`. A next deadline is the earliest `created_at + AUTO_CONFIRM_MS` or `+ UNREVIEWED_EXPIRY_MS` of a pending row. `retire.rs` is not edited.
- All writes use the system actor of this device through `work_outline_mutate`: `CreateUserActionRequest`, `UpdateUserActionRequest`, `ResolveUserActionRequest`. The overflow notice code path (`render.rs:136`) is untouched.
- Proto, additive: `ListDirectivesReply.approvedBase`, `SetDirectiveAutoAccept` params and variant (boxed, `operation_id()` arm added), the project view field `directiveAutoAcceptUserCited` (default false). Doc registry: the op, authorized like `SetManagerReadOnly`, and `mast_management::operations()` lists nothing new (test).
- `EngineRpc::handle` and `crates/rpc/src/lib.rs` are **not** changed (no new method constant), so the routing-completeness test and the stack guard are not affected. If implementation finds it must, that is a deviation and returns to the reviewer.

## 6. Timers: how they render and refresh

Pure function `timer_for(view, now_ms) -> Option<TimerChip>` in `directives_model.rs`; it takes the clock as an argument and the entities hold an injectable `now` closure, so tests never sleep.

| State | Chip | Source |
|---|---|---|
| provisional, before 24 hours | `provisional · confirms in 5h 12m` (minutes under 1 hour, "under a minute" at the end) | `created_at + AUTO_CONFIRM_MS` |
| confirmed by the clock | `confirmed automatically · <date>` | `autoConfirmedAt` |
| proposed, before 7 days | `not in force · expires in 6d 3h` | `created_at + UNREVIEWED_EXPIRY_MS` |
| lapsed | `lapsed unreviewed · <date>` and "Accept anyway" | the resolver status |
| `expiresWhen` | `expires <date>` or `until <item> completes` | `expires_when` |

Dates use the formatter the rest of the app uses (local time zone); this task does not change time zone handling.

Refresh: each open surface (section, expanded card, diff view, dialog) holds one timer task in the store, owned by a weak handle so closing the surface stops it. The task sleeps until the next display tick (60 seconds while any countdown is under 1 hour, 10 minutes otherwise) or the next transition instant plus 1 second, whichever is first. On a transition it **reloads from the engine**, it does not recompute locally, so the section can never disagree with the resolver. Reload also happens on open, on window focus, after any action reply, and when the card request changes (G5). A directive-only change made on another device that raises no card (a user-approved row added elsewhere) therefore shows at the next reload. This is the documented residual of G5.

The card's own priority, counts and "Auto-confirms" fact are corrected by the engine at the next reconcile (at most one tick late); the rows the user acts on are always fresh.

## 7. Replay, restart and stale-reference cases

Expected results go to the reviewer before code. "Test" names are planned. A is the engine card reconciler, U is the UI.

| # | Case | Expected | Test |
|---|---|---|---|
| A1 | Restart after create, before the first update | Same card id on the next pass (op id from previous card id), counts updated once, no second card | `card::restart_after_create_reuses_the_card` |
| A2 | Lost reply on create or update, then a retry | Same op id replays and returns the same id; update with unchanged content writes nothing | `card::lost_reply_replays_create_and_update` |
| A3 | Two devices run the reconciler on the same synced rows | Identical op ids, one row; if their views differ by skew, the dedupe fold shows one card and the other is `deduped` | `card::two_devices_converge_on_one_card` |
| A4 | A user or an old client resolves the card while rows are still pending | No card is re-raised while every pending row is older than `resolution.at`; a row created later raises a new card | `card::resolved_card_returns_only_for_a_newer_row` |
| A5 | Last pending row is reviewed elsewhere | The reconciler resolves the open card (`done`); the UI's own resolve after Accept all is monotone, so whichever runs second writes nothing | `card::empty_pending_set_resolves_once` |
| A6 | A pending row passes 24 hours | It reads confirmed; the card count drops or the card resolves; one keyed notice lists it, updated in place for several; no second notice for the same event on replay | `card::auto_confirm_notice_is_keyed_and_idempotent` |
| A7 | A proposed row passes 7 days | It reads `Rejected(unreviewed)`; one `directive-lapsed` notice for the project; the row is never in force | `card::unreviewed_lapse_notice` |
| A8 | The project is archived or deleted | The open card and notices resolve; nothing new is raised | `card::archived_project_closes_its_card` |
| A9 | `SetDirectiveAutoAccept` turns on with a card that holds only user-cited rows | The card resolves; with an agent row also pending it stays and lists only that row; no approval is written | `card::auto_accept_suppresses_user_cited_only` |
| A10 | Clock skew between devices under the 10 minute margin | At worst a transition is raised a few minutes apart; never flaps, because a resolved card is not re-raised for older rows (A4) | `card::skew_does_not_flap` |
| A11 | More than 8 facts, 40 labels, a very long project name | Facts and labels are capped, title truncated to the request limit | `card::respects_request_limits` |
| U1 | A row is retired, superseded or expires while the card or diff is open; the user clicks ✓ | The call returns `Invalid`; the UI reloads, shows the row's real state ("superseded by D-3"), no retry, a one-line message; nothing else changes | `directive_card::row_changed_since_opened` |
| U2 | Accept all while one row moved | The atomic batch fails; nothing is applied; reload and "N rows changed. Review again." | `directive_card::accept_all_aborts_when_a_row_moved` |
| U3 | A new agent proposal arrives after the user opened the card, then Accept all | It is **not** accepted (D6 sends only the ids shown); the card stays with the new row | `directive_card::accept_all_only_accepts_what_was_shown` |
| U4 | A proposal's 7 days pass while the diff is open | The next deadline reload shows "lapsed unreviewed" with "Accept anyway"; a ✓ click sent before the reload still succeeds (resurrect), by design | `directive_diff::lapse_while_open` |
| U5 | A provisional row auto-confirms while open | Chip becomes "confirmed automatically"; ✓ disappears; ✗ stays and is accepted by the engine (D8) | `directives_model::confirmed_row_keeps_undo` |
| U6 | Reject on an approved row | The engine refuses; the UI shows Retire instead after reload | `directive_card::reject_on_approved_offers_retire` |
| U7 | Retire or edit on a directive that is no longer in force | `Invalid`; reload, state shown | `details_directives::stale_retire` |
| U8 | Unreviewed proposal resurrected, then another device rejects it | Approve beats reject on every device; the UI shows approved after reload | `directive_diff::approve_beats_concurrent_reject` |
| U9 | App restart mid-action | A new `OperationSlot` id is used; repeat approve or reject is a silent skip; edit with the same text rewrites the same value; no duplicate | `directive_card::restart_replays_idempotently` |
| U10 | Lost reply on any review call | The wrapper retries with the same operation id; the state-based skip makes a second delivery harmless | `directives_store::lost_reply_retries` |
| U11 | The project is archived or removed while a surface is open | `NotFound` or `CrossSpace`: "This project no longer exists", surface refreshes | `directive_card::project_gone` |
| U12 | Peer host predates `directive-ledger-v1` or `directive-retire-v1`, or answers `Unsupported` for `SetDirectiveAutoAccept` | The section is hidden or shows "Update Mast on that device" (the `chat_host_reads_directives` pattern); copy actions are disabled with the same text | `details_directives::old_host` |
| U13 | `WritesDisabled`, `Unauthorized`, `LimitExceeded` (more than 400 characters) | Error text under the row, buttons re-enabled, nothing retried automatically | `directive_card::errors_are_shown_in_place` |
| U14 | Hand-off dialog: the diff load fails | No diff block, no checkbox, hand-off proceeds exactly as today, a muted "Couldn't load directive changes" line | `hand_off_directives::load_failure_is_not_blocking` |
| U15 | Hand-off dialog: the ledger changes between open and Confirm | The review sends the ids the user saw; if it fails (U2) the hand-off still proceeds and the completion notice says "N directive changes still need review" | `hand_off_directives::review_failure_does_not_block` |
| U16 | Hand-off reply lost after the review applied | The existing lost-reply recovery finds the successor in the chat list; a retry repeats the review (a silent skip) | `hand_off_directives::lost_reply_after_review` |
| U17 | `ImportDirectives` returns while a card is open, or twice | Second run reports "unchanged N"; rows appear in the same card | `directives_store::import_is_idempotent` |
| U18 | `DismissOwedUpdate` sent to a device that does not host the doc | "Not hosted here", state unchanged; the UI addresses the hosting device from the `file:<deviceId>:` id or the project owner | `directive_diff::dismiss_owed_targets_the_host` |
| U19 | A stale reply arrives for a closed or switched surface | A generation counter drops the reply's UI effect (as `submit_hand_off` does); the store still takes the data | `directives_store::stale_reply_is_dropped` |

## 8. Cancellation mid-action

- No directive RPC is cancellable. Closing the card, the diff view or the dialog while a request is in flight does **not** abort it: the write lands, the UI drops the reply's effect on the closed surface (U19), and the store reloads. Reopening shows server truth.
- A row's buttons are disabled while its call is in flight (the `in_flight` plus `OperationSlot` pattern of `required_actions_view.rs`), so a double click sends one call.
- Escape or Cancel while an Edit field is open and nothing was sent writes nothing. Once Save is sent the field closes only on the reply.
- Review later, closing the diff and collapsing the card write nothing.
- The hand-off dialog keeps today's behaviour: while `submitting` the dialog does not close. Cancelling before Confirm writes nothing, including no review.
- A cancelled `ImportDirectives` (window closed) still finishes on the engine; rows appear in the card later (A-side idempotent).

## 9. Concurrent devices

- One ledger, synced. Every device derives the same status from the same rows, and every device may run the reconciler; deterministic ids (D1, D3) make that safe.
- Approve and reject from two devices converge to approved (IS-T1). Two edits resolve by the register's last-writer-wins and every device shows the same final text after reload.
- The UI never assumes its write is the final state: every reply is followed by a store reload, and a card or notice update from another device (G5) triggers one.
- Per-device state is only UI state: open sections, the notification throttle (D9), the store, the timers.
- Actions that touch device-local effects are addressed: copy retirement is the owning host's (IS-T4 D4), `DismissOwedUpdate` and `ImportDirectives` use `targetDeviceId`, and the diff view says "pending on <device>" until that device reconciles.

## 10. Reuse and change of the P5 Needs You path

**Reused unchanged.** The `RequiredActionsList` entity and its `collect_rows` / sort (`NeedsGroup`), `needs_you_count` and the badge in `status_light`, `UserActionNotifier` (once per request id, Fyi never banners, 4096 cap, silent first snapshot), `OperationSlot`, the resolved-history toggle, the pending **instruction** proposals group (`ActionGroup::Proposals`, "Review proposals", `render_instruction_proposal`) and every P5 selector and test. IS-T4's paired instruction edit and remove proposals appear in that group exactly as today; the diff view links to them.

**Changed, minimally.**

1. `row_for` marks a request whose `dedupe_key` starts with `directives:` as a directive review row. No new `UserActionKind`.
2. `render_row` calls `directive_card::render` for that row instead of the generic Approve, Decline and Dismiss buttons (they are omitted, not hidden, so there is no way to resolve the card from the generic path). All other rows take today's path.
3. The notifier throttle of D9, applied only to the `directives:` prefix.
4. Count and sort are unchanged: a directive card is an ordinary request, `Fyi` or `Normal`.

Not changed: the proposals group, the "Proposed instructions" item section, `proposal_diff.rs`, and the chat-header "N proposed instructions" line. P7 I3 (the operational fallback) stays until David retires it after this is proven (Rev 7).

## 11. IS-T4 hand-over

Items #13 and R3 of the IS-T4 matrix are read as: R3 gives IS-T3 the three RPCs (D11), R13 fixes that they are reachable only from the control RPC surface, which is where the UI calls. IS-T3 therefore adds buttons only and never an agent tool, never a `mast_manage` operation, never a new RPC constant. Delivered: the `copies[].state` chips and retirement plan (diff view and section), `conflictPairs` as "Which holds?", the "Import N directives" flow, dismiss copy (for `orphanedDevice`, `overCap`, or an instruction copy the user leaves), dismiss owed update, and the import trigger. A9 of the IS-T4 matrix (idempotent, no file touched by a dismissal) is asserted from the UI side too: the dismiss buttons send one call and show "Dismissed".

## 12. Preservation inventory

Anything touched keeps its behaviour. Re-review checks each row against the diff, not only the latest commit.

**Needs You** (`required_actions.rs`, `required_actions_view.rs`, `shell/required_actions_ui.rs`)

| Behaviour | Selector or entry | After |
|---|---|---|
| Sort by `(NeedsGroup, created_at, request_id)`; Blocking, Ready, Fyi | `collect_rows`, `NeedsGroup::of` | unchanged; directive cards are Fyi or Normal |
| Approve, "Request changes" or Decline, Dismiss, Details, Open, View PR, Reply, option rows | `render_row`, `required-actions-*` selectors | unchanged for every row that is not a directive card |
| Plan-and-review card with artifact link (`review_artifact`) | `render_row` | unchanged |
| Pending instruction proposals group, "Review proposals" | `render_instruction_proposal`, `ActionGroup::Proposals`, `needs_you_shows_pending_instruction_proposals_and_opens_review` | unchanged |
| Count and badge | `needs_you_count`, `status_light::summarize_state` | unchanged |
| Notify once per id; Fyi no banner; first snapshot silent; 4096 cap | `UserActionNotifier::observe`, `allows_banner` | unchanged; throttle added for the `directives:` prefix only |
| Decision and resolve submit, in-flight guard, history toggle | `required-actions-decision-submit`, `-resolve-submit`, `-history-toggle`, `-list`, `-empty`, `-error` | unchanged |
| Overflow notice `directives-overflow:<project>` | `render.rs:136` | untouched; renders as today |

**Hand-off dialog** (`shell/hand_off_ui.rs`)

| Behaviour | Selector or entry | After |
|---|---|---|
| Dialog, Archive checkbox, submit | `hand-off-dialog`, `hand-off-archive`, `hand-off-submit` | unchanged |
| Summary prefill, refresh only when unedited, workers list, pickers | `refresh_hand_off_details`, `dialog_lists_live_workers_and_prefills_summary`, `dialog_refreshes_after_outline_arrives` | unchanged |
| Operation id from the slot, successor chat id derived, lost reply counts as done | `hand_off_retry_keeps_the_archive_choice_after_a_lost_reply`, `a_lost_reply_counts_as_done_once_the_successor_is_in_the_chat_list` | unchanged; the review runs before it and does not change the id inputs |
| Error keeps the dialog open; stale dialog drops its reply | `submit_error_keeps_dialog_open`, the `chat_id != source` guard | unchanged |
| Archive choice sent as chosen; solo chat without loaded details | `hand_off_submit_sends_summary_and_default_archive_choice`, `hand_off_sends_unchecked_archive_choice`, `solo_chat_can_hand_off_without_loaded_item_details` | unchanged; with no diff the dialog is byte for byte today's |

**Item page** (`details_panel.rs`, `section_state.rs`, `section_summaries.rs`, W5-T12b)

| Behaviour | Selector or entry | After |
|---|---|---|
| Group order and every existing section id, default open, persistence key | `ITEM_SECTIONS`, `PROJECT_SECTIONS`, `SPACE_ROOT_SECTIONS`, `section_defaults_match_pre_change_visibility` | one new id `directives` (Context, directly after `instructions`, default closed), added to `PROJECT_SECTIONS` and `SPACE_ROOT_SECTIONS` only |
| `detail-section-<id>` and `-toggle` selectors | `crate::components::detail_section` | unchanged; new ones `detail-section-directives[-toggle]` |
| Open-state store and forced open | `SectionStore`, `reveal_section` | unchanged; the section forces open only while rows await review |
| `render()` at most 150 lines, file at most 1,700, no new helper over 80 | `render_stays_under_the_line_budget` | holds: one added `section(...)` call, all logic in the new module |
| Instructions section, its directives bullet and its summary chips | `details_instructions.rs:447`, `instructions_summary`, `summary_chips_show_the_counts_listed_in_section_2` | unchanged |
| `required-actions` section and `work-item-required-actions` selector | `details_user_actions.rs:586` | unchanged; the directive card adds one compact line to its list |
| Registry counts | `section_registry_lists_each_block_once_per_kind` (Space root 15) | updated to 16 on purpose, and the project kind by one |

**Engine, proto and doc**

| Behaviour | Entry | After |
|---|---|---|
| Status resolver, 24 hour and 7 day rules, approve beats reject | `resolve_directives`, `base_of` | unchanged |
| IS-T4 retire reconcile and its triggers | `directives/retire.rs` | not edited; the card pass is called beside it |
| Request dedupe fold, in-place update, monotone resolve | `user_actions.rs` | unchanged |
| Pinned envelope bytes, hand-off prompts | IS-T0 and IS-T2 tests | unchanged |
| Authorization table for directive writes | `is_directive_op`, `is_directive_mutation` | unchanged; `SetDirectiveAutoAccept` follows `SetManagerReadOnly` |
| Existing presets and scenarios | `SmallWorld::preset_name`, the ten scenarios | unchanged; one preset added |

## 13. Tests

Pure and engine tests (no GPUI): `card::*` rows A1 to A11 of section 7; `directives_model::{partition_splits_in_force_provisional_proposed_retired, timer_chips_at_each_boundary, next_deadline, pending_ids_for_accept_all_and_user_only, conflict_choice_maps_to_decisions}`; `registry::set_directive_auto_accept_authorization` (user ok, agent, system and admin refused, same as `SetManagerReadOnly`); `directives::list_returns_approved_base`; `mast_management::operations_list_none_of_the_new_ops`; `directive_card_classification` in `required_actions` (key prefix → directive row, others unchanged).

UI tests (`#[gpui::test]`, serial, fake engine through `WorkOutlineActions::scripted` and `OutlineCalls`): rows U1 to U19; `details_directives::{section_summary_chips, empty_state_offers_scan, auto_accept_toggle_sends_op, retired_disclosure, open_diff_opens_modal}`; `directive_card::{buttons_present_and_generic_ones_absent, accept_all_sends_one_review_with_ids, accept_user_only_leaves_agent_rows, edit_saves_and_cancel_writes_nothing, review_later_writes_nothing, records_approved_revision_when_clear}`; `directive_diff::{groups_new_dropped_changed_carried, copy_state_chips, dismiss_copy_and_owed, which_holds_choices}`; `hand_off_directives::{block_shown_only_when_diff_nonempty, accept_all_checked_by_default, confirm_reviews_then_hands_off, unchecked_skips_review}`; `notifier::directive_throttle_once_per_four_hours_per_project`; the updated registry tests. Existing tests listed in section 12 must still pass unchanged.

ui-driver: `world::handoff_directives_preset_parses` and the materializer test that the seeded rows read provisional, proposed and active.

## 14. Light previews and the `handoff-directives.yaml` ui-flow

**Seeding.** New preset `handoff-directives` (registered in `SmallWorld::preset_name` and `from_preset`). Its seed function `seed_directives` goes through `EngineCore` rather than the user RPC client: an agent actor writes proposed rows, an agent actor citing a real user message from a seeded chat transcript writes provisional rows (verified source), a user actor writes active rows, and an `import`-source row comes from the system actor. A project item (`isProject`), a second chat for the hand-off, and a Space-root row complete it. **Risk R-1:** the materializer's `core` handle must allow actor-labelled mutations. If it does not, S8 reports the gap and falls back to the engine's test constructor for the fixtures; the flow is not weakened to user-only rows. Time cannot be advanced in a flow, so timers are covered by unit tests with an injected clock and the preview fixes `now`.

**Preview scenes** (Mast-light only, `--light-only`, one image per scene, published with `artifact_publish` after checking `manifest.json` for the full SHA, branch and clean flag; registered in `all_screens`, `render.rs` and `snapshot.rs` like the W5-T12b scenes): `needs-you-directives` (the mockup's card: `generation 7 → 9`, chips 2 new, 2 dropped, 1 changed, 14 carried, rows D-21 provisional with its confirm timer, D-22 agent proposal, D-7 superseded by D-3, D-12 expired, D-5 changed), `directive-diff` (the mockup's diff view, gen 7 → 9, with copy chips, the computed "What the successor was told" note and one "Which holds?" pair), `details-directives` (item section open: chips "15 active · 2 provisional · 1 proposed · d-rev-14", 4 rows and "Show all 18", "Retired (5)", the auto-accept row), `hand-off-directives` (dialog with the inline diff and "Accept all" checked).

**Flow `crates/ui-driver/scenarios/handoff-directives.yaml`** (`world: { preset: handoff-directives, seed: 1 }`, `screenshot: every-step`; selectors only, because item pages and these surfaces expose no a11y text):

1. Open Needs You; `expect visible #directive-card-<project>`; criterion `handoff-directives.1`.
2. `click #directive-card-open-diff`; `expect visible #directive-diff-dialog` and `#directive-row-<provisional>`; criterion `.2`.
3. `click #directive-row-<agent>-reject`; `expect visible #directive-row-<agent>-state-rejected`; criterion `.3`.
4. `click #directive-diff-close`; `click #directive-card-accept-user`; `expect visible #directive-row-<other-agent>-state-proposed` (an agent row stays) and `not_visible #directive-row-<user-cited>-state-provisional`; criterion `.4`.
5. `click #directive-card-accept-all`; `expect not_visible #directive-card-<project>`; criterion `.5`.
6. Open the item page; `click #detail-section-directives-toggle`; `expect visible #directives-chips` and `#directive-row-<accepted>`; criterion `.6`.
7. `click #directives-auto-accept`; `expect visible #directives-auto-accept-on`; criterion `.7`.
8. `right_click` the seeded chat row, `click #outline-menu-hand-off-chat`; `expect visible #hand-off-directive-diff` and `#hand-off-directive-accept`; criterion `.8`.
9. `click #hand-off-submit`; `expect not_visible #hand-off-dialog`; criterion `.9`.
10. `restart`; reopen Needs You; `expect not_visible #directive-card-<project>`; criterion `.10` (nothing re-raised, rows persisted).

Run with `scripts/ui-flow.sh crates/ui-driver/scenarios/handoff-directives.yaml` on an owned Fedora slot, offscreen, never a nested compositor, not in a quiet window. The flow shows UI actions only; the seed is the only non-UI state.

## 15. Docs

`docs/guide/needs-you.md` (the directive card and its buttons), `docs/guide/work-outline.md` (the Directives section in the Context group list at line 56, and a Directives bullet), `docs/guide/orchestrating.md` (the hand-off dialog diff and what Accept all does), `docs/internal/directives.md` (replace "The Needs You card and copy retirement come in later tasks": add the card reconciler, notices, the rule, timers and `approvedBase`), `docs/internal/ui-preview.md` (four scenes and any `MAST_PREVIEW_*` switch), `docs/changelog.d/IS-T3.md` (one bullet). Review nits go to `docs/internal/` only; no ticket references in code comments.

## 16. Cargo plan (not run here; Fedora owned slots, `scripts/remote-cargo.sh start --admit`, one job per GO, fresh invocation, selection listed with `-- --list` and checked non-zero first)

1. `cargo nextest run -p mast-proto -p mast-doc -E 'test(/directive|set_manager|work_outline_mutation/)'` (S1 proto and registry).
2. `cargo nextest run -p mast-engine -E 'test(/directives::card|card::/)'` (S1).
3. `cargo test -p mast-ui --lib work_outline -- --test-threads=1` and `cargo test -p mast-ui --lib shell:: -- --test-threads=1` (S2 to S7; includes `hand_off`, `required_actions`, `details_sections`, `section_state`).
4. `scripts/ui-preview.sh --light-only --screens needs-you-directives,directive-diff,details-directives,hand-off-directives --styles default --layouts minimal` (one image each).
5. `scripts/ui-flow.sh crates/ui-driver/scenarios/handoff-directives.yaml` plus the existing flows the preservation rows name (`handoff-model-options`, `handoff-open-successor`, `item-model-defaults`).
6. `cargo clippy -p mast-proto -p mast-doc -p mast-engine -p mast-ui -p mast-ui-driver`.
7. The coordinator's integrated-SHA gates (wire, RPC, `cargo nextest run --workspace`, matched-base lint differences per Rev 7). This task does not edit `EngineRpc::handle`.

## 17. Questions for the coordinator (answered; none are David's)

- **Q1.** Accepted: the engine writes the request and the ledger is the truth (D1).
- **Q2.** Accepted: the confirm window stays fixed at 24 hours (D2). The coordinator logs the Space setting as a follow-up; this task adds none.
- **Q3.** Accepted: the per-project rule only suppresses cards and notices and never writes approvals (D4).
- **Q4.** Answered: the coordinator copied the mockup and the laptop design to `~/Work/claude/scratch/`. S3 to S6 are laid out from it (section 4a).
- **Q5.** Accepted: `approvedBase` goes on `ListDirectivesReply` (D5).
- **Q6.** Accepted: the hand-off review is best effort and never blocks (D7).

## 18. Sign-off

Reviewer: _(pending)_. Status: **DRAFT rev 2**. Implementation starts only when this line reads AGREED with the agreed SHA, and a change to the page goes back to the reviewer.
