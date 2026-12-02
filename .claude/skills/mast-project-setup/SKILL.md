---
name: mast-project-setup
description: Use when setting up or restructuring a Mast development project, or when acting as a project Manager or Lead. Covers the plan, requirements matrix, streams, Leads, workers, reviewers, landing, and quota/failover quirks.
---

Lessons from running Mast v0.3.1. Space-specific rules (Cargo slots, worker
models, Auto mode, build targets) live in the Space's directives
(`directive_list`) and Work Outline instructions. This skill defers to them
and never restates them.

## A. Set up the structure first

Do all of this before launching the first worker. Adding it later cost
v0.3.1 days.

- [ ] **Project item.** Create the project item and put the work under it.
- [ ] **Structured plan, pinned on the project item.** Publish with
  `artifact_publish` (kind `plan`, `pinAsPlan: true`) **from a chat that
  belongs to the project item**. Pinning from a child chat pins the plan on
  the child, forks the plan and can unpin the real one. Check the result
  with `artifact_get_plan`.
- [ ] **`requirements` in the plan.** Each REQ carries `tickets`,
  `acceptanceCommands` and `docRequirements`. The plan must pass
  `check_trace` (`crates/engine/src/spec_orchestrator.rs`) and
  `Plan::validate`:
  - Ids are `REQ-1..N` in order. A workstream tag goes in the text, such as
    "W10-B: ...".
  - `requirements.tickets` reference plan ticket ids `T1..Tn`. Put the Mast
    work item ids in the ticket titles.
  - Every REQ names tickets that exist in the plan, and has at least one
    acceptance command and one doc requirement (`Plan::validate`).
  - Context packets stay under their tier cap.
- [ ] **One REQ per verification check**, taken from each workstream's
  "Verification" bullets. Put the status (PASS / MISSING / DEFERRED) as the
  first token of the REQ text (words or ✅/❌/⏸ markers; keep one style).
- [ ] **Expect the Swarm view's "Verification matrix"** to come from this
  plan (`matrix_rows` in `crates/ui/src/work_outline/details_swarm.rs`). A
  markdown matrix document never appears there. A plan without
  `requirements` shows "no requirements matrix".
- [ ] **Keep one owner for the pinned plan.** Maintainers regenerate from
  the matrix and ask the owner to republish from the project item. They do
  not republish from a child item. Keep the generator script outside
  artifact directories.
- [ ] **Streams.** Group items into streams. Give each stream one Lead:
  `create_chat` with `standingRole: "lead"` and `workItemId` set to the
  stream item. The Lead owns its workers, its reviewers and the merge order
  on shared hot files. Set `owned_paths` and `req_ids` on the stream item's
  task spec; the Lead's context packet carries them
  (`crates/engine/src/lead_role.rs`).
- [ ] **Manager scope.** The Manager coordinates Leads, cross-stream items
  and user decisions. It does not run workers for stream items.
- [ ] **Living Docs** (`crates/engine/src/living_docs/`, read with
  `GetLivingDocs`, shown in the Swarm view). Rows are `LivingDocRow` with
  `watch_globs` and `linked_req_ids`. Check these facts before relying on
  them:
  - The engine seeds rows from `default_seed_rules` and the repo doc
    inventory (`docs/**/*.md`, `.mast/artifacts`). The merge-queue land hook
    marks docs owed.
  - No MCP tool or RPC registers a doc or links it to a REQ id. A REQ link
    needs `linked_req_ids` set on a row. Do not promise it.
  - `docs/internal/living-docs.md` says what is wired.
  - Living Docs are only partly wired (`docs/internal/living-docs.md`). Say
    so plainly and don't promise per-REQ doc tracking.
  - Put state docs under `docs/` (or `.mast/artifacts`) so the engine seeds
    them. Require a `docDeltaPaths` entry in worker completions.
- [ ] **Durable-state changes** (replay, restart, hand-off, quota, merge
  queue, proto). Before implementing, agree the failure matrix with the
  reviewer: replay, restart, stale or missing reference, and competing
  cancellation. Put it in the worker's prompt.
- [ ] **Reviewers confirm the REQ row and status** before approving. The
  review prompt names the REQ ids. The reviewer checks that the evidence
  matches the row's command and says which status the row moves to.

## B. Running workers

- [ ] **One task, one item, one worker.** Create the item with
  `work_outline_create_child`, then `create_chat` with `workItemId` and a
  complete `prompt`. Use `idempotencyKey` on every mutation and
  `create_chat`. Reuse the key only to retry the same call.
- [ ] **Workers finish with `report_to_parent`**, passing `completion`
  (`testedSha`, `evidence`). That starts one reviewer on the tested commit.
  A harness without `report_to_parent` (Antigravity) needs the orchestrator
  to start the reviewer by hand and poll with `read_chat`.
- [ ] **Reviewer is a separate chat:** `create_chat` with `role: "reviewer"`
  and `newChat: true` on the same item. Reuse the same reviewer for
  re-reviews with `send_message`. Fresh reviewers re-derive everything.
- [ ] **Review ends in `review_publish`.** `review_get` reads the verdict.
  Do not set the status of the item under review from the reviewer chat.
- [ ] **Cap fix rounds.** Say "make this the final round, only P1/P2" after
  round two. Move P3s and nits to a follow-up.
- [ ] **Batch follow-ups and nits** into one branch with one review and one
  landing, not one branch each.
- [ ] **Land in this order:**
  1. Rebase the branch on the moved release branch.
  2. Re-run the broad suite on the rebased commit.
  3. `git merge --no-ff` into the release branch.
  4. Fast-forward push. Never force-push.
  5. Commit messages carry no agent attribution: no trailers, no
     "Generated with", no agent author. Provider names as product features
     are fine.
  6. Mark the item complete (`work_outline_set_status`) and archive finished
     chats (`archive_chat`, `archivable: true`).
- [ ] **Tell in-flight workers when the release branch moves.**
  `send_message` the new base SHA and whether they need to rebase. Do it
  before they report, not after.
- [ ] **A worker that swaps providers mid-task continues in a new chat.**
  Address follow-ups to the new chat id (`list_chats` on the item), not the
  old one.
- [ ] **Confirm a worker's report by reading the branch** (`git log`,
  `git diff --stat`), not only the report text.
- [ ] **Cheap upkeep chats** (matrix and state-doc edits) run on a
  Haiku-tier model (`list_models` for the id). Do not wake an Opus chat for
  row edits.
- [ ] **Hand off long-running orchestrators** with `hand_off_orchestrator`
  at the context size the Work Outline instructions give. Update the state
  docs first.

## C. Quota, failover and harness quirks

Balanced failover moves worker launches between Claude Code, Codex and
Antigravity when one is over its cap.

- [ ] **Leads do not fail over.** Lead launches and queued Lead turns stay on
  the route they were given. A Lead started on a capped provider never runs
  (friction `ace7583a`). The chat shows a system message "Provider request
  held for <harness>" (`crates/engine/src/quota_probes.rs`).
- [ ] **A replacement Lead can be refused** with "This project's Manager
  already started; your message wasn't sent. Open the Manager instead."
  (`crates/engine/src/work_outline_launch.rs`). That text is misleading.
  Check the Lead's state with `list_chats` and `work_outline_read_subtree`
  before retrying.
- [ ] **Check that a new Lead ran.** `get_chat` and look at `lastMessage`.
  If it is "Provider request held", the Lead is not running. Do not rely on
  it. Start it again when quota allows, or take the stream yourself.
- [ ] **An explicit `harness` or `model` in `create_chat` can still be
  overridden by failover.** After every launch, `get_chat` and compare the
  harness and model with what you asked for. Stop or archive a wrong-model
  chat immediately (`interrupt_chat`, `archive_chat`).
- [ ] **Antigravity records no model** (`model` is null) and may run an
  expensive default. Set the Space's Antigravity worker model first. Use
  `model_stats` to see what ran.
- [ ] **agy 1.5.21 has a ~38 KB MCP tool-declaration budget.** For large
  catalogs it silently drops the largest tools (`report_to_parent`,
  `create_chat`, `review_publish`). The Worker and Verifier catalogs fit.
  Antigravity cannot be a Lead: it has no read-only sandbox. When its
  reports do not arrive, poll with `read_chat`. Plan the launch so the
  orchestrator covers what the worker cannot do.
- [ ] **The running engine must contain the quota fixes** for failover to
  behave. After a quota fix lands: rebuild, stage the install with
  `scripts/install-linux-app.sh`, and ask the user to restart. Keep the
  rollback binary. Never restart the user's app without asking.
- [ ] **File a friction report** (`report_friction`) for any harness bug,
  failed tool call, or flaky test you re-ran. A note in a state doc is
  invisible.

## D. What not to put here

Cargo slots and build targets, worker model choices, Auto mode, branch
bases and quota thresholds are Space rules. Read the directives
(`directive_list`) and the Work Outline instructions at the start of a
session, and follow them over anything in this skill. A directive marked
"proposed" is not in force.

## Quick order for a new project

1. Project item and structured plan with `requirements`, pinned from the
   project item. `artifact_get_plan` returns it.
2. Streams, Leads and their `owned_paths` / `req_ids`. Verify each Lead ran.
3. Matrix upkeep chat on a cheap model, with a rule for who republishes.
4. Workers, one per item, each with a separate reviewer.
5. Land in order, tell in-flight workers, complete items, archive chats.
