# IS-T3 acceptance page: directives UI (Needs You card, diff view, item section, hand-off dialog, timers)

Status: **AGREED** @ `a1c60cadc` (section 18). Rev 4 widens the S1 engine selection (section 16 item 2) and states the toggle's replay mechanism (D4). Rev 2 answered the coordinator's calls on Q1 to Q6 (section 17) and laid S3 to S6 out from the mockup (section 4a). Rev 3 answers reviewer 659c317b's `Matrix gate: CHANGES @ 0ad962082`: C1 to C9 and N1 to N10 (section 19 maps each to where it landed). No production code exists yet and none is written until section 18 reads AGREED.

Item: Mast work item `39054c07` (Rev 7 section 9.8, the IS-T3 row and the notes under it). Coordinator: `58db2c4a`. Design inputs, all read in full: `instruction-supersession-design-20261129.md` (sections 3, 4.3, 5, 7.6, 8 IS-T3, 9, 11), `MACBOOK-ADDENDUM-20261129-instruction-supersession.md`, `docs/internal/directives.md`, `docs/internal/is-t4-acceptance-matrix.md` (D7, D9, D10, D11 with R3 and R13, A5, A6, A9, P3, P4, P6), and `docs/internal/w5-t12b-acceptance.md` for the item-page conventions. The mockup (`mast-artifact:5dbdb035…`, fragment `5dbdb035-handoff-directives-mockup.fragment.html`) and the laptop copy of the design (`4b7cfc4e…`) were supplied by the coordinator in `~/Work/claude/scratch/`; the design copy differs from the one beside the plan only by a two-line decision header. They were not in the Mac's artifact store (friction filed). Section 4a lists what the mockup shows, what this page takes from it, and the few places the data model forces a deviation. Words that say "must" are acceptance criteria.

Base: branch `work/v030-is-t3`, created from `5fc279961` (IS-T4, which contains IS-T2 at `56d0c3b79`) with W5-T12b `c4f54e4dc` merged by merge commit `7976fdc35`. The merge had no conflicts: the two sides touch disjoint files. No Cargo on this Mac; Fedora runs everything later (section 16).

## 1. Scope and slices

Scope is exactly Rev 7: one Needs You card per project, a diff view, a `directives` section on `detail_section`, an inline diff in the hand-off dialog, timers (24 hour auto-confirm, 7 day unreviewed expiry), reuse of the P5 Needs You path, the optional per-project rule for changes citing David (shown as "Skip review for changes citing David"; Rev 7 calls it "always accept"), plus the IS-T4 UI hand-over (copy state, `conflictPairs`, "Import N directives", the three user RPCs). Ordered commits on `work/v030-is-t3`; each slice builds and has its tests before the next starts.

| Slice | Content | Needs Fedora |
|---|---|---|
| S1 | Engine: card reconciler and its own spawned loop (`lib.rs` call), keyed notices, 24 hour and 7 day timers, `SetDirectiveAutoAccept`, `approvedBase` on `ListDirectivesReply` (proto and doc additive) | unit tests, workspace gate at integration |
| S2 | UI data layer: pure model (`directives_model.rs`) and the per-Space store | unit tests |
| S3 | `directives` section on the item page and the Space root page | unit tests, light preview |
| S4 | Needs You card, reusing `required_actions_view.rs` (Fyi classification, no throttle) | unit tests, light preview |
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
| G3 | **No per-project "skip review" rule and no Space setting.** | D2, D4 |
| G4 | **Nothing returns the last approved revision.** `compare` defaults its base to the latest recorded revision of any kind, hand-offs record `approved: false`, and `GetDirectiveSet` returns only the latest revision. Two unapproved hand-offs would show an empty combined diff. | `approvedBase` on `ListDirectivesReply` (D5) |
| G5 | **The snapshot does not carry directives**, so a directive-only registry change does not re-emit the work-outline stream. | The card is a request, so it re-emits when it changes; other surfaces reload at defined moments (section 6) |
| G6 | **ui-driver cannot seed provisional or proposed rows**: its materializer sends user-actor mutations, and a user-actor `proposeDirective` is approved at creation. | The preset seeds through `EngineCore` with agent and system actors (section 14) |

## 3. Decisions

- **D1. The card is an engine-written Required Action, per the design, kept level-triggered.** It is not a UI-derived list. Reasons: it syncs to every device, it already has badge, count and history behaviour, and a UI-only card could not exist on a device nobody has open. The card is a pointer plus counts. **The ledger is the truth:** every row, label, text and timer the UI draws comes from `ListDirectives`, never from the card's fields. A stale card can therefore never show a stale rule.
  - Key `directives:<projectItemId>`, `work_item_id` the project, origin System, kind `Review`, priority **`Fyi` in every case** (C6, D9), never `Blocking`. Title: `Hand-off contents: <project>`, or `Import N directives: <project>` when every pending row has an `import` source. Facts (at most 8): `New`, `Dropped`, `Changed`, `Agent proposals`, and `Auto-confirms at`, whose value is the **earliest auto-confirm instant as a UTC epoch in milliseconds** (a decimal string). **The request's text, facts and priority are device-independent: they contain no local clock string, no time zone and no value that depends on which device wrote them** (C2). The directive card renderer parses `Auto-confirms at` and formats it in the viewing device's local time; a value that does not parse is not shown. An old client that renders the facts generically shows the raw number (waived by the no-old-builds rule).
  - A **pending row** of a project's set is a row whose status is provisional or proposed (not yet reviewed, not lapsed). The set is the Space-root directives plus the project's own, as `in_project_set` defines it, so a Space-root pending row appears in every project's card and reviewing it once clears them all (D10).
  - **Reconcile**, per Space and project (archived projects skipped), reading the card by key first:
    - No pending rows and an open card: resolve it as the system actor (outcome `done`, note "No pending directive changes", no `via`).
    - Pending rows and an open card: `UpdateUserActionRequest` only when the content hash of `(text, facts, priority)` differs from the card's. An update with unchanged content writes nothing.
    - Pending rows and no open card: create one, **unless** the latest card for the key was resolved by a **non-system actor** (the user, or an old client's Dismiss or Approve) and every pending row was created at or before that `resolution.at`. **Only a user-side resolution suppresses a re-raise; a resolution written by a reconciler never does** (C1). So a row that synced late, a row from a device whose clock is behind, and rows that were pending when the rule was turned off all raise a card.
    - The UI never resolves the card after Accept all. **The engine is the only closer** (A5). A card the user "dismisses" through an old client is the only way a non-system resolution appears.
  - **Deterministic ids and replay (C3).** Create op id is the hash of `("directive-card", space, project, previous card id or "none")`. The create carries counts, so a registry replay of that op id with different inputs answers `OperationConflict` (`user_actions.rs:709`). **The reconciler treats `OperationConflict` on create as "already created":** it looks the card up by key, then updates it (`render.rs:150` already tolerates the same error). `UpdateUserActionRequest` has no operation ledger, so its `operation_id` only has to be valid; it is derived from `(card id, content hash)` and carries no replay meaning. Correctness comes from reading the card first and writing only when the hash differs. Resolve is monotone. A retry, a restart or a second device therefore converges on one row; the dedupe fold covers any remainder.
- **D2. The auto-confirm window stays a constant (24 hours); there is no Space setting.** The Rev 7 scope lists only the per-project rule. Status is derived on every device from one constant, so a per-Space window would make devices disagree about what is in force unless the setting also synced and entered the resolver, which changes IS-T1. The design's "Space setting for the window" is recorded as dropped (Q2).
- **D3. Notices are keyed per project and updated in place, not one per directive.** `directive-autoconfirm:<projectItemId>` ("D-21, D-22 confirmed themselves after 24 hours") and `directive-lapsed:<projectItemId>` ("2 proposed directives lapsed unreviewed: D-12, D-13"), kind `Notice`, priority `Fyi`, at most 5 labels then "and N more". They follow D1's reconcile rules (update while open, a new notice only for an event after the last resolution, deterministic ids). A user-confirmed or user-rejected row never produces one.
- **D4. The per-project rule is `SetDirectiveAutoAccept { workItemId, enabled, operationId }`**, a new boxed `WorkOutlineMutation` variant. **Storage (N3):** one additive boolean field `directiveAutoAccept` (default false) on the project's **work-items row**, the same row and the same patch mechanism that holds `isProject` (`registry/work_outline/container_templates.rs`, `materialize.rs`), surfaced as `directive_auto_accept: bool` (serde default) on `WorkItemView`. It is not `SetManagerReadOnly`'s standing-role record, because a project with no Manager has no such record and the rule must work without one. **Replay mechanism.** The `isProject` patch path has no op ledger, so this op gets its own: the same short ring of applied operation ids that `role_model_defaults.rs` keeps on a row (`modelDefaultOps`, `KEEP_OPS` = 16), here a `directiveAutoAcceptOps` field on the same work-items row. **Each toggle click gets a unique operation id** (a fresh `OperationSlot` id per click), **reused only by that click's own retry.** The registry applies the op only when its id is not in the ring, then appends it. A delayed retry of an earlier toggle therefore finds its id in the ring and changes nothing, so it cannot override a later toggle. A second click is a new id and always applies. **Authorization (C4): user only.** It is added to `is_directive_op` (`"setDirectiveAutoAccept"`) and `is_directive_mutation`, so `refuse_assistant_directive_write` refuses it through `mast_manage`, and the dispatcher gets an explicit user-only `matches!` block beside the one for `ReviewDirectives`, so an agent actor is refused too. An agent that could set it could silence the card for its own user-cited proposals. **It never writes an approval.** The resolver stays as is and only the user can approve, so while the rule is enabled for a project, **user-cited rows raise no card and no auto-confirm notice**: they stay provisional and in force and confirm by the clock. Agent-only and import rows are unaffected. The UI label never says "accept" (N3): **"Skip review for changes citing David (they confirm after 24 hours)"**, selector `directives-skip-review`. The design's "same model as `propose_approval_rule`" is not used: that model matches tool calls (Q3).
- **D5. `ListDirectivesReply` gains `approvedBase: Option<{ revisionId, generation, approvedAt }>`**, the latest revision of the requested project whose `approved_at` is set, additive and read-only, computed inside the already boxed `directive_rpc`. The UI passes it as `baseRevisionId` to `CompareDirectiveSets`. When it is absent (an older host, or no approval yet) the UI omits the base (engine default: latest recorded revision, or the empty set). Approved revisions are written by the UI as the **user** (the only actor allowed, `directives.md`).
  - **When.** After a review leaves **no pending row** in the project's set, `RecordDirectiveSetRevision { approved: true }`. Never while rows are still pending, because `diff_sets` treats a proposed row present in both base and target as carried. The hand-off dialog's checked Accept all records the base **even when nothing was pending** but the diff was non-empty (rows already auto-confirmed or approved elsewhere), otherwise the dialog block would never clear.
  - **Op id (C5)** is the hash of `(project, currentHash, approvedBase.revisionId or "none")`, so a set that goes H, H2, H again writes a new revision the second time instead of replaying the first. Skipped when `currentHash` already equals the approved base's hash.
  - **Ownership.** The recording write is a follow-on to the review reply and belongs to **`directives_store`**, not to the surface. Closing the card, the diff view or the dialog does not skip it (section 8). Best effort: if it never lands, the next diff is wider than needed, never wrong.
  - **Residual.** With the skip-review rule on, or after a pure auto-confirm, no UI review happens, so the base goes stale: the diff then lists old rows and `K = L − B` grows. Accepted.
- **D6. Accept all and Accept David's only send explicit decision ids, not `acceptAll`.** The user must accept exactly the rows they saw. A row that changed meanwhile makes the atomic batch fail with `Invalid` or `NotFound`, nothing applies, and the UI reloads and says "N rows changed. Review again." More than 64 rows go in chunks of 64, each idempotent; **a chunk's operation id derives from the ids in the chunk**, so a retry replays and a different chunk is a different write. `reviewId` is set to the card request id. Accept David's only sends approve for the provisional rows only. One call is one review, as the design requires. **Accept all and Accept David's only are disabled while any Edit field is open** (N7). **Edit on a pending row also approves it**: the engine writes an approval with the new text. **Undo** on a row with several pending replacers rejects all of them in one call.
- **D7. The hand-off dialog review is best effort and never blocks the hand-off.** Confirm order: review (awaited), then `hand_off_orchestrator`. Any review error is reported in the completion notice and the hand-off proceeds, because hand-offs never wait on review (design 4.2). Review first so IS-T2 renders the successor's prompt from the accepted set. **For a peer-hosted project the review carries `targetDeviceId` equal to the device that runs `hand_off_orchestrator`** (N6), or the successor could render from a replica that has not yet seen the review and show the accepted rows as "Proposed, NOT in force" (U20).
- **D8. "Undo replacement" is shown only while the replacer is provisional or auto-confirmed**, and it is a reject, which puts the replaced rows back in force. For an approved replacer the resolver keeps its targets retired even after `retire`, so no honest undo exists and none is offered; the row says "Replaced by D-n" and nothing more. **Accepted residual (N9):** an approved wrong supersession cannot be undone from the UI, although design §11 says every row has Undo; a user-actor "re-propose" is a later task. The coordinator is told.
- **D9. No notification throttle: the card is `Fyi` (C6).** `NeedsGroup::of` maps `Normal` to `ReadyToMerge` (heading "Ready", documented "Ready to merge: <branch>") and a missing priority to `Blocking`, so an agent-proposal card at `Normal` would sit under "Ready to merge". Both bands therefore use `Fyi`, which maps to the FYI group in `NeedsGroup::of` and in the notifier's own `match request.priority`; `allows_banner` is false for Fyi, so **directive cards never banner**. Consequences, stated so the coordinator can overrule: the design's `normal` band for agent proposals and its 4 hour notification throttle are dropped (there is nothing to throttle); the signal is the Needs You count, the status-light badge and the "Agent proposals" fact. Notification output follows the existing Fyi behaviour for notices, and this task adds no notification path. **Rollup, accepted explicitly (N5):** any open request, a Fyi card or a notice included, marks its project and its ancestors `UserActionRequired` (`materialize.rs:1086`), as the existing overflow notice already does. `RequiredActionRow` gains a `directive_review: bool` field, so row literals in tests are updated.
- **D10. Space-root page.** The `directives` section also appears on the Space root page (it lists the Space-root rows, no card, no setting). A Space-root pending row in a Space with no project gets no card (documented residual). A single Space-root pending row raises one card **per project** (N9), each listing it; reviewing it once clears them all.

## 4. Surfaces, data and actions

Reads use `WorkOutlineActions.call(method, params, decode)` (retry with the same operation id, `WorkOutlineError::from_wire_message`). Writes use `.mutate()` or the RPC wrappers. Every directive call carries `targetDeviceId` when the surface belongs to a peer-hosted project, as the other directive RPCs forward.

| Surface | Module (new in bold) | Reads | Actions |
|---|---|---|---|
| Directive model and store | **`work_outline/directives_model.rs`** (pure), **`work_outline/directives_store.rs`** | `ListDirectives { spaceId, workItemId: <project>, status: all }` (views, `conflictPairs`, `approvedBase`); `GetDirectiveSet` for the generation label | none; owns reload, generation guard, deadline timer |
| Item page section | **`work_outline/details_directives.rs`**; registry in `section_state.rs`; chips in `section_summaries.rs`; one `section(...)` call in `details_panel.rs` after `render_instructions_section` for projects, and one at `details_instructions.rs:1177` for the Space root; it renders nothing for a plain item (N1) | store | row ✓ / Edit / ✗ / Retire / Undo replacement (`ReviewDirectives`), `SetDirectiveAutoAccept` (the skip-review toggle, projects only), "Open diff", "Scan for directives" (`ImportDirectives`) |
| Needs You card | **`work_outline/directive_card.rs`**, called from `required_actions_view.rs::render_row`; classification in `required_actions.rs::row_for` | the card request (counts, facts); rows from the store | Accept all, Accept David's only, row ✓ / Edit / ✗, Review later (closes the expansion, writes nothing), Open diff. No Dismiss, no Approve or Decline on this card |
| Diff view | **`work_outline/directive_diff.rs`**, a `WorkOutlineModal` variant opened through `shell/work_outline_ui.rs` | `CompareDirectiveSets { spaceId, projectItemId, baseRevisionId: approvedBase }` plus the store for text, copies and `conflictPairs` | same row actions, "Which holds?" choices, dismiss copy, dismiss owed update |
| Hand-off dialog | **`shell/hand_off_directives.rs`**, one child inserted in `hand_off_ui.rs::hand_off_card` above the summary field | `CompareDirectiveSets` for the chat's project, store for text | the "Accept all" checkbox, then `ReviewDirectives` before `hand_off_orchestrator` (D7) |
| Notifier and grouping | `required_actions.rs::{NeedsGroup::of, UserActionNotifier}` | requests | none; directive cards are Fyi and never banner (D9). No clock is added |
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
- Header: crumbs `Needs you · Review · <project>`; title `Hand-off contents: generation B → now` (B is `approvedBase.generation`; the diff target is the current set, which can be ahead of the latest recorded generation L, so the title says "now"; plain `Hand-off contents` when there is no `approvedBase`; `Import N directives` when every pending row is an `import` row); chips `N new`, `N dropped`, `N changed`, `N carried`, and on the right `K hand-offs merged` where K = L − B when K > 1. The title and facts are drawn by the UI from the ledger; the request's own text is the device-independent title of D1.
- Facts strip: `David-cited changes auto-confirm in <earliest>` (only while a provisional row exists; formatted on this device from the `Auto-confirms at` epoch or from the ledger rows) and `Agent proposals are not in force until accepted` (only while a proposed row exists).
- Groups in order **New**, **Dropped**, **Changed**, each a list of rows: mono id (`D-21`), text (replaced wording struck through, with `→ superseded by D-3 "…"` on dropped rows), then meta chips: kind, topic (mono), state (`in force · provisional`, `proposed · not in force`, `superseded`, `expired`), source (`David · <date time>` for a verified user message, the chat's short title for an agent row with `(no David message)`, `import` for scanner rows), `N copies to retire` from `copies`, and the timer chip (section 6). Row buttons on the right per the table in section 4.
- Footer: **Accept all** (primary), **Accept David's only**, **Open diff**, and **Review later** pushed right.

**Diff view.** Crumbs `<project> · Directives · <base revision> → <current>`; chips `gen B · approved <date>` (plus the holder's short title only when the revision has one) and `now`; a **Show carried (N)** toggle (carried hidden by default). Table, columns ID, "Gen B (approved)", "Now", "Copies and what happens": a replaced row shows `D-7 → D-3`; an expired row shows `— expired (<reason>)`; new rows show `—` on the left and `No copies yet` on the right. The copies column lists each copy with its state chip (section 4). A closing note, **What the successor was told**, is **computed from the set**, not stored: "D-3, D-5, D-21 are in force. D-22 is proposed, not in force. Retired: '<old wording>'. Ignore that wording wherever it appears." (in force and provisional rows, proposed rows, up to 10 retired wordings). "Which holds?" pairs and the dismiss buttons sit below the table, and a static line **"Live chats get this at their next turn"** (no count) stands in for the design's "live chats notified" retire-plan item (N8).

**Item page section `directives`.** Summary chips `N active`, `N provisional`, `N proposed`, and the latest revision id. Body: table with columns ID, Kind, Directive, Source · since, the provisional marker as a chip in the source cell, the first 4 rows with **Show all N**, **Retired (N)** and **Open diff** buttons, and the hint `Undo any change from its row`. Row actions appear on hover or focus, not as a fifth column. The project's skip-review toggle (D4, label "Skip review for changes citing David (they confirm after 24 hours)") is a quiet row under the buttons. The existing `required-actions` section shows the card as one compact line, `Hand-off contents · N to review`, that opens the card; no buttons there. **The section is collapsible and is never forced open (C8):** its registry default stays closed, pinned by `section_defaults_match_pre_change_visibility`. While rows await review it carries an attention-toned chip, and **it opens once per item-page open, for the session only, when the project has pending rows and the user has no stored choice for it**, through `reveal_section` (which never writes the preference). A user who collapses it keeps it collapsed. The card's Open diff and the compact line also call `reveal_section`.

**Hand-off dialog.** The inline block sits above the summary field: chips (new, dropped, changed), up to 5 changed or new rows in the card's row form without row buttons, **Open diff**, and an `Accept all` checkbox, checked by default. With no change the block is absent.

**Deviations the data model forces** (the reviewer may reject any):

| Mockup shows | This page does | Why |
|---|---|---|
| "Successor Manager 4c1e is already running with the provisional set" | omitted | `DirectiveSetRevision.holderChatId` exists but the engine never records it (the only writer, `render.rs:127`, passes `None`), so the UI cannot say who is running it |
| "2 hand-offs + 1 change merged" | `K hand-offs merged` only | mid-session changes are not counted per generation |
| `6 live workers notified` chip on a row | omitted; the copies chip says `N copies to retire`, and the diff view has the static line above | live-chat notices are sent, not stored per directive, and chat-packet copies read `UnsupportedKind` (`retire.rs:216`) |
| ✓ and Undo on an expired-by-condition row (D-12) | no buttons on that row | there is no replacer to approve or reject, and no op acknowledges an expiry |
| `+ 17 directives` chip on the Instructions section | `instructions_summary` unchanged | its output is pinned by `summary_chips_show_the_counts_listed_in_section_2`; counts live on the Directives section |
| `David · msg 11-29 15:02` | `David (cited) · proposed <directive created time>` | a verified source carries ids and an excerpt, not the message time, and an agent may propose hours after the message |
| `gen 7 · Manager 99fd · approved …` holder | holder shown only when the revision has `holderChatId` | as row 1 |

## 5. Engine changes (S1)

- `crates/engine/src/directives/card.rs` (new): `reconcile_card_space(space, now_ms)` implementing D1 and D3, with a pure `plan(views, requests, settings, now) -> Vec<Step>` so every case in section 7 is a table test with no clock and no registry.
- **The loop (C9).** The existing loop is `retire.rs::spawn` with a fixed `TICK`, spawned at `crates/engine/src/lib.rs` (the `if !soak` block, with `work_queue_cancel`). A deadline-driven sleep does not fit it, so **`retire.rs` is not edited and the card pass gets its own task: `directives::card::spawn`, started at the same `lib.rs` spawn site, under the same `!soak` guard, with the same cancel token.** The one edit is that call in `lib.rs`, which is listed as a changed file. The task runs at startup, on a registry change (2 second debounce, as the retire loop does), and on its own timer: it sleeps until `min(next deadline, 5 minutes)`, where a next deadline is the earliest `created_at + AUTO_CONFIRM_MS` or `+ UNREVIEWED_EXPIRY_MS` of a pending row. The pass is single-flight. **The card's own writes are registry changes and retrigger the pass.** C2 (device-independent content) and C3 (read first, write only on a hash difference, `OperationConflict` means "already created") make the second pass write nothing, so the loop converges; A13 pins it.
- All writes use the system actor of this device through `work_outline_mutate`: `CreateUserActionRequest`, `UpdateUserActionRequest`, `ResolveUserActionRequest`. The overflow notice code path (`render.rs:136`) is untouched.
- Proto, additive: `ListDirectivesReply.approvedBase`; `SetDirectiveAutoAccept` params and variant (boxed, `operation_id()` arm added); `WorkItemView.directive_auto_accept` (default false). Doc registry: the op and the work-items field (D4); `is_directive_op`, `is_directive_mutation` and the dispatcher's user-only block (C4); the refused-ops sentence at `mast_management.rs:50` and `docs/mcp.md` name the op; `mast_management::operations()` lists nothing new (test).
- **`EngineRpc::handle` and `crates/rpc/src/lib.rs` are not edited** (no new method constant), so the routing-completeness test and the stack guard are unaffected by edits. The new boxed variant adds one pointer to the `WorkOutlineMutate` deserialization path that `handle` already runs (N4), and `approvedBase` is computed inside the already boxed `directive_rpc`. The integrated-SHA `cargo nextest run --workspace` still covers both, and is not waived by this paragraph. If implementation finds it must edit `handle`, that is a deviation and returns to the reviewer.
- **Gating on old hosts (N2).** `WorkOutlineMutate` is local-only and not forwardable, so a peer can never answer `Unsupported` for `SetDirectiveAutoAccept`; no new capability string is added. Reads and review ops forwarded to a peer host are gated on its `directive-ledger-v1`, copy ops on `directive-retire-v1`. An older host's `ListDirectivesReply` has no `approvedBase`, so the UI falls back to omitting the base. An old peer ignores the new work-item field. An old client renders the card with the generic Approve, Decline and Dismiss buttons (waived by the no-old-builds rule).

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

The card's counts and `Auto-confirms at` fact are corrected by the engine at the next reconcile (at most one tick late); the rows the user acts on are always fresh.

## 7. Replay, restart and stale-reference cases

Expected results go to the reviewer before code. "Test" names are planned. A is the engine card reconciler, U is the UI.

| # | Case | Expected | Test |
|---|---|---|---|
| A1 | Restart after create, before the first update | Same card id on the next pass (op id from the previous card id); counts updated once; no second card. If the create is replayed after one more row arrived, the registry answers `OperationConflict`; the reconciler reads it as "already created", finds the card by key and updates it (C3) | `card::restart_after_create_reuses_the_card` |
| A2 | Lost reply on create or update, then a retry (also after another row arrived in between) | Create: same op id with possibly different inputs gives `OperationConflict`, handled as in A1, never shown to the user. Update: no op ledger, so the retry reads the card first and writes only if the content hash differs, so an update that already landed writes nothing | `card::lost_reply_replays_create_and_update`, `card::create_conflict_means_already_created` |
| A3 | Two devices run the reconciler on the same synced rows | Identical op ids, one row; if their views differ by skew, the dedupe fold shows one card and the other is `deduped` | `card::two_devices_converge_on_one_card` |
| A4 | A user, or an old client, resolves the card while rows are still pending | No card is re-raised while every pending row is at or before that **non-system** `resolution.at`; a row created later raises a new card (C1) | `card::user_resolved_card_returns_only_for_a_newer_row` |
| A5 | Last pending row is reviewed on any device, including this one through Accept all | **The engine reconciler is the only closer**: it resolves the open card (`done`). The UI sends no resolve; a second device's reconciler writes nothing (monotone) | `card::empty_pending_set_resolves_once` |
| A6 | A pending row passes 24 hours | It reads confirmed; the card count drops or the card resolves; one keyed notice lists it, updated in place for several; no second notice for the same event on replay | `card::auto_confirm_notice_is_keyed_and_idempotent` |
| A7 | A proposed row passes 7 days | It reads `Rejected(unreviewed)`; one `directive-lapsed` notice for the project; the row is never in force | `card::unreviewed_lapse_notice` |
| A8 | The project is archived or deleted | The open card and notices resolve; nothing new is raised | `card::archived_project_closes_its_card` |
| A9 | `SetDirectiveAutoAccept` turns on with a card that holds only user-cited rows | The card resolves; with an agent row also pending it stays and lists only that row; no approval is written | `card::auto_accept_suppresses_user_cited_only` |
| A9b | The rule is turned back off while user-cited rows are still pending, older than the reconciler's own earlier resolve | A new card is raised: a system-written resolve never suppresses (C1) | `card::rule_off_reraises_pending_user_cited_rows` |
| A10 | Clock skew between devices under the 10 minute margin | At worst a transition is raised a few minutes apart; never flaps, because a user-side resolve is the only suppression (A4) and reconciler-written content is device-independent (A13) | `card::skew_does_not_flap` |
| A11 | More than 8 facts, 40 labels, a very long project name | Facts and labels are capped, title truncated to the request limit | `card::respects_request_limits` |
| A12 | A row created offline on device B shortly before the reconciler resolved the card, synced after it (`created_at < resolution.at`) | The reconciler resolved it, so it does not suppress: a new card is raised and the row is reviewed (C1) | `card::late_synced_row_older_than_a_system_resolve_raises_a_card` |
| A13 | Two reconcilers with different time zones and clocks on the same rows | Identical request content (no local time anywhere in text, facts or priority); a second pass on each device writes nothing; no write loop at the 2 second debounce (C2, C9) | `card::two_zones_converge_and_the_second_pass_writes_nothing` |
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
| U12 | The host is older than `directive-ledger-v1` or `directive-retire-v1`, or its reply has no `approvedBase` | Section hidden or "Update Mast on that device" (the `chat_host_reads_directives` pattern); copy actions disabled with the same text; with no `approvedBase` the diff base is omitted and the diff is wider. (`SetDirectiveAutoAccept` is local-only and has no peer path, N2) | `details_directives::old_host`, `directives_store::missing_approved_base_falls_back` |
| U13 | `WritesDisabled`, `Unauthorized`, `LimitExceeded` (more than 400 characters) | Error text under the row, buttons re-enabled, nothing retried automatically | `directive_card::errors_are_shown_in_place` |
| U14 | Hand-off dialog: the diff load fails | No diff block, no checkbox, hand-off proceeds exactly as today, a muted "Couldn't load directive changes" line | `hand_off_directives::load_failure_is_not_blocking` |
| U15 | Hand-off dialog: the ledger changes between open and Confirm | The review sends the ids the user saw; if it fails (U2) the hand-off still proceeds and the completion notice says "N directive changes still need review" | `hand_off_directives::review_failure_does_not_block` |
| U16 | Hand-off reply lost after the review applied | The existing lost-reply recovery finds the successor in the chat list; a retry repeats the review (a silent skip) | `hand_off_directives::lost_reply_after_review` |
| U17 | `ImportDirectives` returns while a card is open, or twice | Second run reports "unchanged N"; rows appear in the same card | `directives_store::import_is_idempotent` |
| U18 | `DismissOwedUpdate` sent to a device that does not host the doc | "Not hosted here", state unchanged; the UI addresses the hosting device from the `file:<deviceId>:` id or the project owner | `directive_diff::dismiss_owed_targets_the_host` |
| U19 | A stale reply arrives for a closed or switched surface | A generation counter drops the reply's UI effect (as `submit_hand_off` does); the store still takes the data | `directives_store::stale_reply_is_dropped` |
| U20 | Hand-off dialog for a project hosted on a peer | The review is sent with `targetDeviceId` of the device that runs `hand_off_orchestrator`, before the hand-off, so the successor's prompt renders the accepted rows as in force (N6) | `hand_off_directives::review_targets_the_hand_off_host` |
| U21 | The surface is closed after the review reply, before the approved-base write | The store still records the approved base (D5); only the closed surface's UI effect is dropped | `directives_store::closing_the_surface_still_records_the_approved_base` |
| U22 | A directive card is classified | Fyi group, never banners, no Dismiss, Approve or Decline; any other request is classified as today (C6) | `required_actions::directive_card_classification` |

## 8. Cancellation mid-action

- No directive RPC is cancellable. Closing the card, the diff view or the dialog while a request is in flight does **not** abort it: the write lands, the UI drops the reply's effect on the closed surface (U19), and the store reloads. Reopening shows server truth.
- A row's buttons are disabled while its call is in flight (the `in_flight` plus `OperationSlot` pattern of `required_actions_view.rs`), so a double click sends one call.
- Escape or Cancel while an Edit field is open and nothing was sent writes nothing. Once Save is sent the field closes only on the reply.
- Review later, closing the diff and collapsing the card write nothing.
- The hand-off dialog keeps today's behaviour: while `submitting` the dialog does not close. Cancelling before Confirm writes nothing, including no review.
- A cancelled `ImportDirectives` (window closed) still finishes on the engine; rows appear in the card later (A-side idempotent).
- The approved-base write that follows a review is owned by the store, so cancelling or closing any surface does not skip it (D5, U21).

## 9. Concurrent devices

- One ledger, synced. Every device derives the same status from the same rows, and every device may run the reconciler; deterministic ids (D1, D3) make that safe.
- Approve and reject from two devices converge to approved (IS-T1). Two edits resolve by the register's last-writer-wins and every device shows the same final text after reload.
- The UI never assumes its write is the final state: every reply is followed by a store reload, and a card or notice update from another device (G5) triggers one.
- Per-device state is only UI state: open sections, the store, the timers.
- Actions that touch device-local effects are addressed: copy retirement is the owning host's (IS-T4 D4), `DismissOwedUpdate` and `ImportDirectives` use `targetDeviceId`, and the diff view says "pending on <device>" until that device reconciles.

## 10. Reuse and change of the P5 Needs You path

**Reused unchanged.** The `RequiredActionsList` entity and its `collect_rows` / sort (`NeedsGroup`), `needs_you_count` and the badge in `status_light`, `UserActionNotifier` (once per request id, Fyi never banners, 4096 cap, silent first snapshot; unchanged, no clock added), `OperationSlot`, the resolved-history toggle, the pending **instruction** proposals group (`ActionGroup::Proposals`, "Review proposals", `render_instruction_proposal`) and every P5 selector and test. IS-T4's paired instruction edit and remove proposals appear in that group exactly as today; the diff view links to them.

**Changed, minimally.**

1. `row_for` marks a request whose `dedupe_key` starts with `directives:` as a directive review row. No new `UserActionKind`.
2. `render_row` calls `directive_card::render` for that row instead of the generic Approve, Decline and Dismiss buttons (they are omitted, not hidden, so there is no way to resolve the card from the generic path). All other rows take today's path.
3. `NeedsGroup::of` and the notifier need no change: a directive card is `Fyi`, which both already map to the FYI group with no banner (C6, D9). A test pins the classification.
4. Count is unchanged (an ordinary request). `RequiredActionRow` gains `directive_review: bool`.

Not changed: the proposals group, the "Proposed instructions" item section, `proposal_diff.rs`, and the chat-header "N proposed instructions" line. P7 I3 (the operational fallback) stays until David retires it after this is proven (Rev 7).

## 11. IS-T4 hand-over

Items #13 and R3 of the IS-T4 matrix are read as: R3 gives IS-T3 the three RPCs (D11), R13 fixes that they are reachable only from the control RPC surface, which is where the UI calls. IS-T3 therefore adds buttons only and never an agent tool, never a `mast_manage` operation, never a new RPC constant. Delivered: the `copies[].state` chips and retirement plan (diff view and section), `conflictPairs` as "Which holds?", the "Import N directives" flow, dismiss copy (for `orphanedDevice`, `overCap`, or an instruction copy the user leaves), dismiss owed update, and the import trigger. A9 of the IS-T4 matrix (idempotent, no file touched by a dismissal) is asserted from the UI side too: the dismiss buttons send one call and show "Dismissed".

## 12. Preservation inventory

Anything touched keeps its behaviour. Re-review checks each row against the diff, not only the latest commit.

**Needs You** (`required_actions.rs`, `required_actions_view.rs`, `shell/required_actions_ui.rs`)

| Behaviour | Selector or entry | After |
|---|---|---|
| Sort by `(NeedsGroup, created_at, request_id)`; Blocking, Ready, Fyi | `collect_rows`, `NeedsGroup::of` | unchanged; directive cards are Fyi, so none lands in Ready |
| Approve, "Request changes" or Decline, Dismiss, Details, Open, View PR, Reply, option rows | `render_row`, `required-actions-*` selectors | unchanged for every row that is not a directive card |
| Plan-and-review card with artifact link (`review_artifact`) | `render_row` | unchanged |
| Pending instruction proposals group, "Review proposals" | `render_instruction_proposal`, `ActionGroup::Proposals`, `needs_you_shows_pending_instruction_proposals_and_opens_review` | unchanged |
| Count and badge | `needs_you_count`, `status_light::summarize_state` | unchanged |
| Notify once per id; Fyi no banner; first snapshot silent; 4096 cap | `UserActionNotifier::observe`, `allows_banner` | unchanged; no throttle and no clock are added |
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
| Group order and every existing section id, default open, persistence key | `ITEM_SECTIONS`, `PROJECT_SECTIONS`, `SPACE_ROOT_SECTIONS`, `section_defaults_match_pre_change_visibility` | one new id `directives`: group Context for projects, directly after `instructions`; group `SpaceRoot` in `SPACE_ROOT_SECTIONS` (call site `details_instructions.rs:1177`); default closed; renders nothing for plain items, `ITEM_SECTIONS` untouched |
| `detail-section-<id>` and `-toggle` selectors | `crate::components::detail_section` | unchanged; new ones `detail-section-directives[-toggle]` |
| Open-state store and forced open | `SectionStore`, `reveal_section` | unchanged; the new section is never forced open (C8), it uses `reveal_section` once per page open when no choice is stored |
| `render()` at most 150 lines, file at most 1,700, no new helper over 80 | `render_stays_under_the_line_budget` | holds: one added `section(...)` call, all logic in the new module |
| Instructions section, its directives bullet and its summary chips | `details_instructions.rs:447`, `instructions_summary`, `summary_chips_show_the_counts_listed_in_section_2` | unchanged |
| `required-actions` section and `work-item-required-actions` selector | `details_user_actions.rs:586` | unchanged; the directive card adds one compact line to its list |
| Registry counts | `section_registry_lists_each_block_once_per_kind` (Space root 15) | updated on purpose: Space root 15 to 16, and the project kind by one |

**Engine, proto and doc**

| Behaviour | Entry | After |
|---|---|---|
| Status resolver, 24 hour and 7 day rules, approve beats reject | `resolve_directives`, `base_of` | unchanged |
| IS-T4 retire reconcile and its triggers | `directives/retire.rs` | not edited; the card pass is its own task spawned beside it in `lib.rs` (C9) |
| Request dedupe fold, in-place update, monotone resolve | `user_actions.rs` | unchanged |
| Pinned envelope bytes, hand-off prompts | IS-T0 and IS-T2 tests | unchanged |
| Authorization table for directive writes | `is_directive_op`, `is_directive_mutation`, the dispatcher's explicit user-only blocks | existing entries unchanged; `setDirectiveAutoAccept` is added to both lists and gets a user-only block (C4) |
| Existing presets and scenarios | `SmallWorld::preset_name`, the ten scenarios | unchanged; one preset added |
| Registry and wire decode of old data | `WorkItemView`, `ListDirectivesReply` | additive; old JSON decodes with the field defaults (N10) |
| `lib.rs` spawn site | `directives::retire::spawn` call and its `!soak` guard | unchanged; one sibling call added |

## 13. Tests

Pure and engine tests (no GPUI): `card::*` rows A1 to A13 of section 7; `directives_model::{partition_splits_in_force_provisional_proposed_retired, timer_chips_at_each_boundary, next_deadline, pending_ids_for_accept_all_and_user_only, conflict_choice_maps_to_decisions}`; `registry::set_directive_auto_accept_authorization` (user ok; agent, system and admin refused) and `registry::set_directive_auto_accept_applies_once_per_operation_id` and `registry::delayed_retry_of_an_earlier_toggle_does_not_override_a_later_one` (on, off, then the retry of the first on: the field stays off; also a ring overflow case at 16 ids), plus `details_directives::each_toggle_click_uses_a_new_operation_id_and_a_retry_reuses_it`; the assistant-refusal test for the new op, next to the existing directive assistant-refusal test (`mast_manage` is refused); `mast_management::operations_list_none_of_the_new_ops`; `directives::list_returns_approved_base`; `directives::approved_base_op_id_changes_when_the_base_changes` (H, H2, H writes three revisions, C5); a decode test that old `ListDirectivesReply` JSON (no `approvedBase`) and old work-item rows (no `directiveAutoAccept`) decode with the new field defaults; `required_actions::directive_card_classification` (key prefix gives a directive row, Fyi group, no banner, any other request unchanged).

UI tests (`#[gpui::test]`, serial, fake engine through `WorkOutlineActions::scripted` and `OutlineCalls`): rows U1 to U22; `details_directives::{section_summary_chips, empty_state_offers_scan, skip_review_toggle_sends_op, retired_disclosure, open_diff_opens_modal, never_forced_open_and_collapses, reveals_once_per_open_without_a_stored_choice}`; `directive_card::{buttons_present_and_generic_ones_absent, accept_all_sends_one_review_with_ids, accept_user_only_leaves_agent_rows, accept_buttons_disabled_while_editing, edit_saves_and_cancel_writes_nothing, edit_also_approves, undo_rejects_every_pending_replacer, review_later_writes_nothing, records_approved_revision_when_clear, sends_no_resolve}`; `directive_diff::{groups_new_dropped_changed_carried, copy_state_chips, dismiss_copy_and_owed, which_holds_choices}`; `hand_off_directives::{block_shown_only_when_diff_nonempty, accept_all_checked_by_default, confirm_reviews_then_hands_off, unchecked_skips_review, records_base_when_nothing_is_pending}`; the updated registry tests. Existing tests listed in section 12 must still pass unchanged.

ui-driver: `world::handoff_directives_preset_parses` and the materializer test that the seeded rows read provisional, proposed and active and that the seeded card exists after the seed's reconcile call. Run by `cargo test -p mast-ui-driver` (section 16).

**Selection check.** Each filtered selection in section 16 is first listed with `-- --list`; a test asserts nothing, but the runner step fails the GO when the listed count is zero. The `card::` regex is broad on purpose and is checked against the list for the names above.

## 14. Light previews and the `handoff-directives.yaml` ui-flow

**Seeding.** New preset `handoff-directives` (registered in `SmallWorld::preset_name` and `from_preset`). Its seed function `seed_directives` goes through `EngineCore` rather than the user RPC client: an agent actor writes proposed rows, an agent actor citing a real user message from a seeded chat transcript writes provisional rows (verified source), a user actor writes active rows, and an `import`-source row comes from the system actor. **Two projects**: project A holds the card flow, project B (with its own chat and its own pending rows) holds the hand-off dialog flow, so Accept all on A cannot empty B's diff (C7). A Space-root row completes it. **After seeding, the materializer calls `card::reconcile_space` once and the flow starts with `settle`**, so step 1 never depends on the engine loop's first tick. Whether the loop runs in the driver's embedded `EngineCore` is checked at S8 (it is started at the `lib.rs` spawn site, which the driver may not run); the seed's explicit pass is idempotent either way. **Risk R-1:** the materializer's `core` handle must allow actor-labelled mutations. If it does not, S8 reports the gap and falls back to the engine's test constructor for the fixtures; the flow is not weakened to user-only rows. Time cannot be advanced in a flow, so timers are covered by unit tests with an injected clock and the preview fixes `now`.

**Preview scenes** (Mast-light only, `--light-only`, one image per scene, published with `artifact_publish` after checking `manifest.json` for the full SHA, branch and clean flag; registered in `all_screens`, `render.rs` and `snapshot.rs` like the W5-T12b scenes): `needs-you-directives` (the mockup's card: `generation 7 → 9`, chips 2 new, 2 dropped, 1 changed, 14 carried, rows D-21 provisional with its confirm timer, D-22 agent proposal, D-7 superseded by D-3, D-12 expired, D-5 changed), `directive-diff` (the mockup's diff view, gen 7 → 9, with copy chips, the computed "What the successor was told" note and one "Which holds?" pair), `details-directives` (item section open: chips "15 active · 2 provisional · 1 proposed · d-rev-14", 4 rows and "Show all 18", "Retired (5)", the skip-review row), `hand-off-directives` (dialog with the inline diff and "Accept all" checked).

**Flow `crates/ui-driver/scenarios/handoff-directives.yaml`** (`world: { preset: handoff-directives, seed: 1 }`, `screenshot: every-step`; selectors only, because item pages and these surfaces expose no a11y text):

1. `settle`; open Needs You; `expect visible #directive-card-<projectA>` and `#directive-card-<projectB>`; criterion `handoff-directives.1`.
2. `click #directive-card-open-diff` (A); `expect visible #directive-diff-dialog` and `#directive-row-<provisional>`; criterion `.2`.
3. `click #directive-row-<agent>-reject`; `expect visible #directive-row-<agent>-state-rejected`; criterion `.3`.
4. `click #directive-diff-close`; `click #directive-card-accept-user`; `expect visible #directive-row-<other-agent>-state-proposed` (an agent row stays) and `not_visible #directive-row-<user-cited>-state-provisional`; criterion `.4`.
5. `click #directive-card-accept-all` (A); `expect not_visible #directive-card-<projectA>` (the engine closes it; allow the poll timeout); B's card stays visible; criterion `.5`.
6. Open project A's item page; `click #detail-section-directives-toggle`; `expect visible #directives-chips` and `#directive-row-<accepted>`; criterion `.6`.
7. `click #directives-skip-review`; `expect visible #directives-skip-review-on`; criterion `.7`.
8. `right_click` project B's seeded chat row, `click #outline-menu-hand-off-chat`; `expect visible #hand-off-directive-diff` and `#hand-off-directive-accept`; criterion `.8`. B still has pending rows, so the block is present by §4a.
9. `click #hand-off-submit`; `expect not_visible #hand-off-dialog`; `expect not_visible #directive-card-<projectB>`; criterion `.9`.
10. `restart`; reopen Needs You; `expect not_visible #directive-card-<projectA>` and `#directive-card-<projectB>`; criterion `.10` (rows persisted, nothing re-raised).

No existing flow covers Needs You rows, so the card row path is covered by the gpui tests of section 13 and by this flow only.

Run with `scripts/ui-flow.sh crates/ui-driver/scenarios/handoff-directives.yaml` on an owned Fedora slot, offscreen, never a nested compositor, not in a quiet window. The flow shows UI actions only; the seed is the only non-UI state.

## 15. Docs

`docs/guide/needs-you.md` (the directive card and its buttons), `docs/guide/work-outline.md` (the Directives section in the Context group list at line 56, and a Directives bullet), `docs/guide/orchestrating.md` (the hand-off dialog diff and what Accept all does), `docs/mcp.md` (the refused-ops sentence names `setDirectiveAutoAccept`), `docs/internal/directives.md` (replace "The Needs You card and copy retirement come in later tasks": add the card reconciler and its loop, notices, the skip-review rule, timers and `approvedBase`), `docs/internal/ui-preview.md` (four scenes and any `MAST_PREVIEW_*` switch), `docs/changelog.d/IS-T3.md` (one bullet). Review nits go to `docs/internal/` only; no ticket references in code comments.

## 16. Cargo plan (not run here; Fedora owned slots, `scripts/remote-cargo.sh start --admit`, one job per GO, fresh invocation, selection listed with `-- --list` and checked non-zero first)

1. `cargo nextest run -p mast-proto -p mast-doc -E 'test(/directive|auto_accept|work_outline_mutation|delayed_retry|operations_list|assistant_cannot/)'` (S1 proto and registry).
2. `cargo nextest run -p mast-engine -E 'test(/directives::|assistant_management/)'` (S1: the card reconciler, `directives::list_returns_approved_base`, and the `rpc::assistant_management` refusal test for the new op).
3. `cargo test -p mast-ui --lib work_outline -- --test-threads=1` and `cargo test -p mast-ui --lib shell:: -- --test-threads=1` (S2 to S7; includes `hand_off`, `required_actions`, `details_sections`, `section_state`).
4. `scripts/ui-preview.sh --light-only --screens needs-you-directives,directive-diff,details-directives,hand-off-directives --styles default --layouts minimal` (one image each).
5. `scripts/ui-flow.sh crates/ui-driver/scenarios/handoff-directives.yaml` plus the existing flows the preservation rows name (`handoff-model-options`, `handoff-open-successor`, `item-model-defaults`).
6. `cargo test -p mast-ui-driver` (the preset parse test and the materializer test, C7).
7. `cargo clippy -p mast-proto -p mast-doc -p mast-engine -p mast-ui -p mast-ui-driver`.
8. The coordinator's integrated-SHA gates (wire, RPC, `cargo nextest run --workspace`, matched-base lint differences per Rev 7). This task does not edit `EngineRpc::handle`, but the new boxed variant is on its deserialization path (section 5), so the workspace GO is required.

## 17. Questions for the coordinator (answered; none are David's)

- **Q1.** Accepted: the engine writes the request and the ledger is the truth (D1).
- **Q2.** Accepted: the confirm window stays fixed at 24 hours (D2). The coordinator logs the Space setting as a follow-up; this task adds none.
- **Q3.** Accepted: the per-project rule only suppresses cards and notices and never writes approvals (D4).
- **Q4.** Answered: the coordinator copied the mockup and the laptop design to `~/Work/claude/scratch/`. S3 to S6 are laid out from it (section 4a).
- **Q5.** Accepted: `approvedBase` goes on `ListDirectivesReply` (D5).
- **Q6.** Accepted: the hand-off review is best effort and never blocks (D7).

## 18. Sign-off

Reviewer: 659c317b. Status: **AGREED** @ `a1c60cadc` (rev 4, `Matrix gate: AGREED @ a1c60cadc`, relayed by the coordinator). Implementation follows this page, and a change to it goes back to the reviewer.

## 19. Review record

Reviewer 659c317b, `Matrix gate: CHANGES @ 0ad962082`. The coordinator's calls on C1 to C9 are applied as given.

| Item | Where it landed |
|---|---|
| C1 re-raise loses rows | D1 (only a non-system resolution suppresses; UI never resolves), A4, A5, A9b, A12 |
| C2 local clock string in the card | D1 (`Auto-confirms at` as a UTC epoch, no local text), section 6 tail, A13 |
| C3 replay, `OperationConflict` | D1 (conflict on create means already created; update op id carries no replay meaning), A1, A2 |
| C4 `SetDirectiveAutoAccept` user-only | D4 (`is_directive_op`, `is_directive_mutation`, explicit block), section 5, section 12, tests in section 13 |
| C5 approved-revision op id | D5 (base id in the hash, ownership by the store, dialog case, residual), U21 |
| C6 priority group | D1, D9 (Fyi in every case; throttle and the `normal` band dropped), section 10, U22 |
| C7 flow and Cargo | section 14 (two projects, seed reconcile and `settle`, reordered steps), section 16 item 6 |
| C8 section forcing | section 4a (never forced, `reveal_section` once per open), section 12 |
| C9 the loop | section 5 (`card::spawn` at the `lib.rs` site, `retire.rs` not edited, retrigger and convergence) |
| N1 Space root | section 4 table, section 12 |
| N2 gating and old clients | section 5, U12 |
| N3 storage and label | D4 |
| N4 `handle` path | section 5, section 16 item 8 |
| N5 notifier clock and rollup | D9 (no clock needed; rollup accepted) |
| N6 peer-hosted hand-off | D7, U20 |
| N7 D6 and D8 details | D6 |
| N8 mockup deviations | section 4a table and static line |
| N9 residuals | D8, D10 |
| N10 tests | section 13 |

## 20. Deviations found during implementation

Added after AGREED @ `a1c60cadc`, in the manner of IS-T4's section 7a. Sections 1 to 19 are unchanged; the reviewer judges these at the code review.

- **Selectors are unique per surface (section 14 flow).** The flow driver fails on an ambiguous locator, and the card, the diff view and the item section would otherwise share `directive-row-<label>`, with two projects' cards on screen at once. Card footer and card selectors carry the project id (`directive-card-accept-all-<project>`, `-accept-user-`, `-open-diff-`, `-review-later-`), card rows are `directive-card-row-<project>-<label>[-state-<slug>|-reject|…]`, diff rows `directive-diff-row-<label>…`, section rows `directives-row-<label>…`, dialog rows `hand-off-directive-row-<label>…`. The flow file uses these names; its ten criteria are unchanged.
- **Step 10 of the flow does not restart.** The driver's `restart` action works only for the scheduled-pins fixture (`serve.rs`). Step 10 closes and reopens Needs You instead. Persistence across a restart is therefore **not** covered by the flow, only by the registry and engine tests.
- **The card loop runs in the driver.** The driver requires `MAST_SOAK=1`, and `lib.rs` starts the retire loop only under `!soak`. `directives::card::spawn` is started under `!soak || cfg!(feature = "ui-driver-hooks")` so the engine closes cards in the flow (steps 5, 9, 10). A soak run without the driver hooks is unchanged.
- **Card fact semantics.** `New` counts pending rows that replace nothing, `Changed` pending rows that replace something, `Dropped` the directives replaced; zero counts are omitted. The reconciler also skips a Space whose outline inputs and directive rows are unchanged since its last clean pass.
- **Card writes use `work_outline_mutate` directly**, with no engine op-ledger keys, as `render.rs` does for its notice; the engine ledger would replay an update whose content returns to an earlier state.
- **`SetDirectiveAutoAccept` refuses a non-project item** with `Invalid`.
- **Compact line.** `Hand-off contents · N to review` shows on any non-global request list, so it also appears in the chat Item tab; N is the card's New plus Changed facts. "Open diff" from the hand-off dialog replaces the dialog (one modal at a time), so the typed summary is lost.
- **Code review @ `542f75c91` (659c317b, CHANGES), fixed in the next commit.** Create op ids now derive from the sorted pending ids and the newest `created_at` (the card and the notices), because the 50-request window can hide the previous card; a pass that skipped a create is never cached as clean. A lapsed proposal is listed under Dropped in the card and diff so "Accept anyway" is reachable. Dismiss errors are shown beside the chip, `DismissOwedUpdate` is addressed to the document's device, the diff cannot replace a hand-off dialog that is submitting, and the item page now reloads on window focus. Flow steps 3 and 6 were corrected. `U13` stays as built: `ImportDirectives` and the dismissals go to the Space host, not "this device", which is defensible for peer-hosted projects.
- **Known gaps (not closed, no Cargo here):** the card tests use a standalone `RequiredActionsList` harness rather than `m4_overview`; hand-off block button clicks are tested through Shell methods because the test host may clip them; preview dates use the local time zone; with skewed clocks two devices can alternate resolve and create until the slower clock passes a confirm instant (bounded, documented in `directives.md`); the same pending set returning after its last card has aged out out of the 50-request window reuses the first create id and is retried on later passes rather than raised at once; a notice a person closed that ages out no longer holds back older events; per-window focus and Escape in the edit field have no test; flow steps 9 and 10 are unverified selectors.
- **Nothing in this task compiled.** All Rust here is unbuilt and untested; the first Fedora run is expected to need fixes.
