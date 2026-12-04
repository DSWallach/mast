# Orchestrating with coordinator and worker chats

One chat (the coordinator) can start other chats (workers) on items below its own and collect their results. You talk to the coordinator. The workers do the work in their own worktrees.

For the standing roles (Coordinator, Manager, Lead, Reviewer, Verifier and Worker), the Space Manager and the Mast Manager, see [Roles](roles.md).

## How it works

Every Claude Code and Codex chat in a project gets the `mast-agent` MCP server. The coordinator uses these tools:

- `work_outline_create_child` makes a child item. Pass `linearIssue` with an issue identifier or URL to link it.
- `work_outline_link` attaches a Linear issue or GitHub PR to the caller’s item or a descendant.
- `work_item_external_run_upsert` records a run that executes outside a local harness, such as a codespace, on the caller's item or a descendant, and `work_item_external_run_list` reads them back. Record a run when you start it and end it (`expectedAlive: false` or an `outcome`) when it finishes. The Tracker lists the runs on the coordinator's items, with what the hosting device last observed about each (see Watching external runs).
- `create_chat { workItemId, prompt, model, idempotency_key }` starts a worker on its item, a descendant, or another item in its project. It reuses a live chat on that item and sends the prompt with the composer's auto delivery (a running worker is steered, unlike an agent's plain `send_message` note); set `newChat: true` to force a new chat, and always set it for a reviewer or a second worker on the same item. It uses the same launch path as **Start Chat**, so the target item's instructions and execution setup apply. A worker is never given a wider sandbox than its parent. A Lead's own runs are read-only, but its stored sandbox (never wider than the Manager's) caps its workers, and they get workspace-write by default on any harness (Antigravity included), even under a Lead stored read-only. A Manager's worker started without an explicit config uses the Manager's approval mode, so a Manager on Auto starts workers on Auto. Pass `contextWindow` (a choice from `list_models`: for Claude default, 200k, 250k, 500k, 750k or 1m; for Codex a token count the model lists) to cap its context; a worker, reviewer or role chat started without it gets the Space's window on any harness (200K unless set; on any harness whose model lists a window option (Claude Code, Codex, Antigravity) a window above the model's largest launches at that largest with a note, and any other size the model does not offer is rounded up to the next size it does, with a note), which keeps long worker sessions from resending hundreds of thousands of tokens on every call.
- `work_outline_read_subtree` lists the items, chats and open Required Actions below the coordinator.
- `wait_for_turn`, `read_chat` and `list_chats` read a worker's progress and reply.
- `send_message` sends a worker a follow-up.
- `work_outline_resolve_user_action_request` resolves a request a direct child raised.
- `archive_chat` archives a worker once it is finished (see below).

Workers can report back to their coordinator. They can also raise a Required Action, which the coordinator finds with `work_outline_read_subtree`.

## Watching external runs

The device that owns the Space watches its live runs with your own `gh` login. A run is live while it is expected alive, not ended, on an item that is not archived, and updated within the Space's stale-days setting. The watcher is read-only. It lists your codespaces and reads each box's run directory and tmux session. It never starts, stops, creates or deletes a box, and it never signs in. If `gh` is signed out or its login lacks the codespace scope, every live run reads "unknown" with the reason, and the watcher retries every 15 minutes. If `gh` is not installed when Mast starts, no watcher is created until the next start.

What it sees stays on that device. Other devices show the recorded run and "not observed on this device".

A run reads as one of running, done, failed(N), orphaned, stalled, needs human or unknown.

- **Orphaned** means "no exit seen". The box is shut down, or its tmux session is gone, and no exit file was read. The watcher never wakes a stopped box to check. A run that finished and then idled out between two looks looks the same as one that was killed.
- **Unknown** covers a transient box state (starting, shutting down), a failed probe, a `gh` problem, and the first look after Mast restarts.
- **Needs human** is a running run whose item has an open Required Action.

Setting up: each Space has a capacity cap (default 5, because `gh` does not report it), an optional box limit (GitHub's limit on codespaces that exist; Shutdown boxes count and only deleting one frees a slot, so the header shows `6/15 boxes` and nothing wakes when it is reached), a stale-days limit (default 7), and the conventions for probing a box: the run directory, the exit file, an optional output file and the tmux session. The directory and session may use `{runTag}`. With no run directory set, boxes are listed but never probed, and runs read "unknown: probe not configured".

Cost: a list call every 3 minutes while any run is live (every minute for 5 minutes after a change), none while idle, and at most one `gh codespace ssh` per box every 5 minutes. A failing call backs off, doubling up to 15 minutes. Several runs on one box share one ssh call.

Wakes: the run's owner chat, if it is an orchestrator, otherwise the item's orchestrator, is woken when a run finishes, fails or is orphaned (after two consecutive looks), when the number of running boxes reaches the cap, and once when a run has been unknown for 15 minutes. A restart does not repeat a wake. This follows the chat's master wake switch only.

A probe can count as box activity and delay idle shutdown; this has not been verified on a real box.

One race remains. `gh codespace ssh` starts a box that is not running. The watcher re-reads a box's state just before connecting (and skips a box within 90 seconds of its idle-out time), but a box that idles out in the few seconds between that read and the connection can be woken briefly. It idles out again on its own.

## The Ready-to-merge flow

1. The coordinator creates an item per task and starts a worker chat on each with a self-contained prompt.
2. Each worker makes its own branch and git worktree, calls `bind_chat_worktree` so the Changes pane shows that worktree, does the work, pushes the branch and marks its item completed.
3. The worker raises a Required Action titled **Ready to merge: <branch>**. The detail says what changed, which tests ran and what to try.
4. The coordinator sees the action, merges the branch, and resolves the action.
5. Meanwhile the status light and Dock badge show you which chats are working and which need you. A **Ready to merge** action counts as ready, not as needing you. Pending instruction proposals count toward the status light’s Input state and the Dock badge.

The merge step belongs to one chat. Say so in the instructions on the coordinator's item.

## Hand off to a new chat

From any active chat, choose **Hand off to new chat…** from its chat menu or header overflow. Review the prefilled summary and worker list, choose whether to archive the source, and confirm. Mast selects the successor, transfers active workers and queued wakes, and links the old chat to the successor. The successor starts on the same item with the summary, a reference to the source conversation, workers and open requests. Solo chats can hand off without workers. For remote chats, update Mast on the hosting device if handoff support is unavailable. The successor can read its recorded predecessors even after you archive them. A chat without an item gets one automatically. The successor keeps the source's working directory or worktree, session settings and managed account when the harness stays the same. It also keeps the source's title, whether you set it or Mast generated it, with no suffix; a source without a title leaves the successor to be titled automatically.

Mast writes the successor's picture of the work itself, from its own records, rather than relying on the predecessor's summary. When a Manager, Lead or Coordinator (a chat with workers) hands off, the first prompt (from the dialog, `hand_off_orchestrator`, an automatic Manager or Coordinator hand-off, the credit-limit continuation and a context swap) starts with a **Hand-off packet**: a header naming the role, the scope item, the predecessor chat and what triggered the hand-off, then **Active items** (the item's open subtree with each owner chat, branch and worktree), **Workers** (state, harness and model, context use and last report), **Open Required Actions**, **Queue** (build jobs, a pending orchestrator wake and scheduled tasks for the item), **Pending reports** (worker reports not yet delivered) and **Recent messages from David** (your last five messages to the predecessor, quoted verbatim; messages relayed from other chats are left out). Owners come only from records, never from the summary. The packet stays under 12,000 characters: a section that would run over shows a count of what it left out and the tool that lists the rest. Pending reports are still held and will arrive as wakes, so the successor should not act on them twice. Every part of the prompt has its own heading saying whether it is current or history and who wrote it: Mast's note on why the hand-off happened comes first, then the packet, then the predecessor's summary as its brief, marked as history; messages you queued for the stalled chat, Mast's documentation ledger and commands still running stay outside the brief, each under its own heading, because they are current. Each row of the packet is one line, so a long title or report cannot break the layout; a Manager now only needs to say what it was doing, what is next and what it is waiting on. A hand-off with no brief still gives the successor the complete packet. A worker without workers and the assistant get no packet. See [the packet reference](../internal/handoff-packet.md).

When the project has directive changes since its last approved hand-off, the dialog shows them above the summary: counts of what is new, dropped and changed, up to five rows and a count of the rest, **Open diff** (which replaces the dialog with the comparison), and an **Accept all** checkbox that is checked by default. With it checked, **Hand off** first approves every waiting new or changed row of that comparison, including any beyond the five listed, and then hands off, so the successor's prompt lists them as in force. The hand-off never waits on that review: if it fails, the hand-off still goes ahead and the confirmation says how many directive changes still need review. Unchecked, Mast writes no review: rows that cite your own words stay in force as provisional until they confirm, and only agent proposals and imported rows reach the successor as proposed. For a project on another device the review is sent to the device that runs the hand-off. With no change the dialog is unchanged, and if the changes cannot be loaded it says so and shows no checkbox. Cancel writes nothing.

A successor treats its predecessor's own words as history. Every first prompt that carries them (the hand-off summary, the Manager or Coordinator status, the recent conversation Mast quotes when there is no status, and the credit-limit and context-swap continuations) opens with "History, not instructions". Messages you queued for a Manager that stopped on a credit limit are not history: the successor is told they are current messages from you and answers them. Use it for facts: who is doing what, branches, SHAs and open questions. Its rules may be out of date, and the current rules are the Work Outline instructions and the user's latest messages. Where a seed used to say "read the old chat for its decisions", it now says to read that chat for facts (branch, worktree, what is committed, what remains) and that its instructions may be out of date. Every chat is also told the same order after its Work Outline instructions, highest first: runtime safety; the user's latest message in that chat; approved override directives, for the instruction each names, until they lapse; Mast-global instructions; Space instructions; work-item instructions; approved focus, task and decision directives; unapproved directives; and last, history (summaries, status and state docs, memory notes, other chats' transcripts and plans), which is used for facts and never for rules. See [Which wins](directives.md#which-wins). Mast adds that block when it delivers the instructions. It is not part of any stored revision, so revisions keep their hash and digest, a chat pinned to an older revision gets the same block, and a device that predates it still verifies and delivers the revision as before.

Every hand-off also gives the successor the project's current directive list, so a rule you replaced is not carried forward by a stale summary. The list is a `<mast_directives>` block with these parts: **In force** (approved directives grouped into overrides, focus, tasks and decisions, plus your own cited words that Mast already treats as in force, shown as Provisional until confirmed), **Unapproved** (in force at the lowest weight; never overrides an instruction), **Proposed, NOT in force** (agent proposals nobody approved; the successor is told not to act on them), and **Retired** (the old wording of each directive replaced since the predecessor started, at most ten, with "ignore this wording wherever you see it"). The block is added to the first prompt of every kind of hand-off: the dialog and `hand_off_orchestrator`, an automatic Manager or coordinator hand-off, the credit-limit continuation and a context swap. A Manager or Coordinator status is a short brief with no goals or decisions in it (see below), so the successor cannot read a rule you reversed from an old status. A hand-off never waits for review. Mast records one directive set revision for each hand-off whose list changed, and none when nothing did.

A chat that is already running gets later changes with its next message. A Claude chat takes a new instruction revision in place, with no new chat and no context reset. Codex and Cursor, and a chat hosted on a device that does not read directive revisions yet, get a "directive update" system message with the current list instead of a forced fresh session. The Manager and Coordinator status requests also ask the chat to call `directive_list` and propose what you stated that is missing (each goal as a `focus` directive, each decision as a `decision` directive), and a coordinating chat whose last message from you contains words such as "instead", "from now on", "never" or "always" is reminded once to propose it. A list too long for a hand-off cuts proposals and then unapproved rows first, then collapses the oldest decisions and preferences into a count, never drops an override, focus, task or rule, and ends with a count and a pointer to `directive_list`; Mast adds a short note to the prompt and raises one notice in Needs You when it left something out.

When the chat holds a standing role (a project's manager or the assistant), the hand-off also moves the role to the successor and always archives the source, whatever the archive choice in the dialog says. The old chat disappears from the sidebar, Overview, the archived list and `list_chats` (archived or not) but stays readable with `read_chat`. If you have it open, the pane switches to the successor on its own.

When a pinned chat hands off, its successor takes its place in **Pinned**. If the successor already has a pin, it keeps its position and Mast removes the source pin. This also applies when a Manager hands off automatically, including after a credit or usage limit. Later pin edits stay in effect when Mast sees the same hand-off again.

A role chat can only hand off through a host that moves roles. If the chat's host is older, Mast stops before starting anything and asks you to update that device. A hand-off that is interrupted midway keeps the role on the old chat; hand off again with the same summary and settings to finish it, and no second successor is started. Retrying a hand-off that already finished returns the same successor, even if that successor has since handed off again. Asking again from a reopened dialog or after a restart with the same summary and settings resumes the interrupted hand-off instead of starting another.

## The Manager status record

A project's manager keeps one artifact on the project item, **Manager status**, with a new revision for every update. It is what a replacement manager starts from after a hand-off, and you can open it from the item like any artifact. It is a short brief: an `Updated:` line, then exactly three sections, **What I was doing**, **What is next** and **What I am waiting on**, each at most 1,500 characters and "None" when empty. The hand-off packet already lists the work items, workers, Required Actions, queue, worker reports and your recent messages from Mast's own records, so the brief leaves them out.

Goals and decisions are not in the brief. The manager records each goal you set with `directive_propose` `kind: focus` and each decision with `kind: decision`, and Mast refuses a status that has a Goals, Decisions or Standing preferences section. The Coordinator status, which any other coordinating chat publishes, is the same brief under the same rules.

A status written in the old layout (goals and priorities, active work items and workers, decisions, open questions, standing preferences, recent user requests; or an old free-form Coordinator status) is still accepted until the role publishes its first brief. At its first hand-off Mast moves it to the brief. Each goal becomes an unapproved focus directive (sub-bullets under a goal stay part of it) and each decision or standing preference an imported decision proposal, unless the ledger already holds that wording, so a decision you retired is not proposed again; a decision listed twice is proposed once. A section longer than 1,500 characters is cut, and the cut names the stored revision that holds the full text. Open questions become **What I am waiting on**, an old Coordinator status's next steps become **What is next**, and the work items, workers and recent requests are dropped because the packet renders them. The successor gets the brief and never the old decisions as text. Stored revisions are not changed. If the ledger refuses the rows (a paired device without directive ledger v2 refuses a focus row), the successor gets the old status with its Decisions and Standing preferences replaced by a pointer to the directive list.

Mast watches the context of every coordinating chat: a Manager, a Lead, or any chat that has live workers it started. Two rules apply, and whichever fires first wins.

- **Percentage of the limit.** The limit is the one chosen for the chat (the Context Window choice, or the model's own window when none is chosen). At 80 percent Mast asks the chat to publish a fresh status; at 92 percent it hands off immediately from the latest status. Usage is judged at the most the current harness session has reported, so a compaction does not hide a crossing: Claude Code compacts a chat with a chosen window at about 87 percent of it, mid-turn. A chat that was asked for its status and then compacted is handed off immediately, as at 92 percent. A fresh harness session starts the count again.
- **Token limit per Space.** A coordinating chat is also handed off when its context reaches an absolute number of tokens, 250,000 by default, however large its window is. A 1M window would otherwise let a coordinator grow to 800,000 tokens before the percentage rule acted. The limit is the Space setting `coordinatorHandoffTokens`, changed with the `setCoordinatorHandoffTokens` Work Outline mutation (user only; there is no settings control for it yet); `0` leaves only the percentage rule. An assistant is not a coordinator and has no token limit.

A Manager publishes a Manager status; any other coordinating chat publishes a Coordinator status, an artifact with the role `coordinator-status`. The successor starts from that status, not from the old transcript. A coordinator that publishes none is still handed off once the status turn is over, and the successor is told to read the old chat; a status older than the request is never presented as current. A Manager that does not answer a token-limit request is handed off the same way. At that point a coordinator that was asked for its status and did not answer goes without its older status (the successor reads the old chat), while a Manager keeps its latest. A chat that has grown to 1.2 times the limit (at most 300,000 tokens, or the limit itself when that is higher) is handed off at once. The role (if any), the live workers and the pending worker reports move to the successor, and messages you send to the old chat from the composer go to the successor.

Mast hands a chat off only at a quiet point: between turns, with nothing queued for it, no command it started still running, and no worker report being delivered to it (a wake that was dispatched but whose turn never ran does not count). A chat past 92 percent, compacted after its status request, or past the ceiling above is handed off even with a command running, so one that keeps launching long watchers cannot defer forever. A landing needs no check of its own: it is a git operation the merge queue records, and its report reaches the coordinator as a worker report. If a hand-off comes due at any other time, it waits for the next turn to end. Changing the limit applies from the next turn, and lowering it below the current usage can trigger a hand-off then. A system notice in the old chat says when a hand-off is paused or its first turn was rejected, and Mast retries with the same successor. If another hand-off already owns the role, the automatic one pauses and clears itself once the role has moved. The manager can also publish a status manually after changing project state.

The successor's first prompt also carries the project's documentation ledger. Mast tracks which documents a landed change owes an update (an `OwedUpdate` row), which no longer match the code (drift), and which have queued worker notes (pending deltas). An automatic Manager hand-off lists every such row in the successor's prompt after the status, with each document's queued deltas capped as below; fresh documents are left out. The ledger is kept by the engine, not the old chat, and the merge queue records each landed commit in it, so the successor owes exactly what its predecessor owed. At most 32 queued notes are listed per document, followed by "N more deltas". When Mast has run its documentation consolidation pass (see Plans and artifacts), the prompt adds one line: how many worker notes were rejected because `git diff` or the build log did not support them, and where the project's promoted rules live (`.mast/artifacts/<project>/project-memory.md`). A manual hand-off from the dialog does not carry the ledger yet.

The personal assistant, when it holds the standing Assistant role, hands off on its first idle turn at 80 percent of its chosen context limit. It has no status to checkpoint, so the successor is told to read the old chat. The designation and the role move together, and the same pause-and-retry rules apply. This runs whatever the scheduled task's refresh setting says, because it protects against a full context window rather than scheduling a fresh chat.

Upgrading preserves existing queued messages. Reminders queued by an earlier build have no reliable marker that distinguishes them from ordinary messages, so they are not automatically removed; a prompt already accepted by a harness cannot be recalled. Older hosts can continue to create or deliver reminders until they are upgraded or fenced.

The Manager's role instructions tell it to publish a new status at the end of every turn that changed state. Mast does not send a per-turn reminder when one is missed; the 80 percent checkpoint request above still applies.

The manager cannot write files, so it publishes the document as text with `artifact_publish`. Any chat inside the project can read the latest revision with `briefing_read` and `kind: "manager-status"`. Chats in other projects cannot see it.

## Manager → Lead → Worker

A big project can add a middle tier. A **Lead** owns one slice of the project (one work item and everything under it), starts and watches that slice's Workers, and tells the Manager how it stands. The Manager then talks to at most four Leads instead of every Worker.

| Tier | Depth | Sandbox | Starts |
| --- | --- | --- | --- |
| Manager | 0 | read-only | Leads, its own Workers, and the Manager of a project inside its own |
| Lead | 1 | read-only runs; its Workers can still write | its Workers |
| Worker | 2 | writes in its own worktree | nothing |

Depth counts from the nearest Manager. A Manager that another Manager started, adopted or was moved under is depth 0 for its own project, so its Leads and their Workers are depths 1 and 2 as usual.

Start a Lead with `create_chat` on the slice's item, `standingRole: lead` and the Manager's chat as `parentChatId`. Mast refuses:

- a Lead whose parent is not the project's Manager, a Lead on the project itself, and a fifth Lead in one project;
- a Worker under a Worker of a Lead (depth 3), and a seventh Worker under one Lead. Archive a finished chat to free its place;
- a Lead prompt over about 8,000 tokens. Send the slice and the contracts it depends on, not the whole project;
- a Lead whose `itemBudget` is more than the project's budget minus the other Leads', or whose `ownedPaths` overlap another Lead's. A Worker's `ownedPaths` and `itemBudget` must sit inside its Lead's the same way.

A Lead's Workers are your ordinary Workers: they report to the Lead with `report_to_parent`, and the Lead's wakes tell it when they finish or get stuck. **The Manager never sees those events**, not even when the Lead is archived or has wakes turned off. A Worker's Required Actions still show in Needs You.

When a Lead reports to the Manager, Mast sends a *Lead digest*: the first part of the report, cut to about 350 tokens, with the Lead's item and chat ids. Put the outcome, blockers and PR links first. A Manager that needs the detail reads the Lead's chat with `read_chat`.

A Lead hands off like any other chat (`hand_off_orchestrator`), and an automatic hand-off at 80% context uses a Lead prompt, not the assistant's. The successor takes over the Lead role for the same item, stays read-only under the same Manager, and its Workers follow it. A hand-off does not count as a new Lead.

### Managers of projects inside a project

A Manager can make an item inside its project a project of its own (the `project` step of `work_outline_admin`) and give it a Manager:

- **Start one** with `create_chat` on that project, `standingRole: manager`. The new Manager takes the Manager role's default model and has the starting Manager as its parent, so it reports there.
- **Adopt an existing chat** with the `work_outline_admin` step `adopt_manager {projectId, chatId}`. The chat must be below the calling Manager (its child or a descendant) or assigned to an item inside the caller's project. An unparented chat elsewhere in the Space, or a chat of another project, is refused. The adopting Manager becomes the chat's parent.

Only the Manager of a project that strictly encloses the new one can do either. The project's own Manager, a Lead and a Worker are refused, and so is a slot that already has a Manager.

### Moving a chat under another chat

`work_outline_admin` takes `reparent_chat {chatId, parentChatId|null}` in its own call. A Manager may move a chat assigned inside its project under itself or under another chat of that project. A Lead or Manager chat moves only under a Manager (or the Manager moving it), never under a Worker or a Lead. Cycles, archived chats and moves across Spaces are refused. In an admin chat every move needs your approval first.

In the app, right-click a chat in the Outline: **Move under <name>** lists the Managers and Leads it can move under (only Managers, for a Lead or Manager chat), and **Detach from parent chat** removes its parent. A chat hosted on another device is moved through that device, which must be connected and running a Mast that supports it; a refused move shows a notice with the reason. Held Worker updates follow a moved chat to its new parent, and its later reports go there.

### A Lead on a paired device

A Lead can run on a paired device (for example the desktop). Start it from your own Mast server, not the paired device's: `create_chat` with `standingRole: lead`, `workItemId` set to the slice's item, `peer` set to the paired device's saved name (`mast peer list`), and `peerProject` set to a Space id on that device (its `list_projects`). The Lead exists there with no task yet: send its first prompt with the paired device's `send_message`. The paired device must be on a build that advertises `lead-tier-v1`; an older one is refused before anything is created.

Your own engine admits the Lead, exactly as it does a local one, before it asks the device to create it:

- Only the project's Manager may start it. A Lead, or a Worker of one, is refused.
- The four-Lead limit counts the Leads on your device and on every paired device together, so a fifth Lead is refused wherever it would run. The count lives with the project, so it survives a Manager hand-off. A Lead archived on its device, or whose item is Completed, frees its slot.
- The Lead's lease comes from its item's `ownedPaths` in your outline, and is checked against every other Lead of the project, local or paired.
- A paired device creates a Lead only for this request. A plain `createChat` that names a Lead is refused there, so a paired device's MCP server cannot start one. As defence in depth the device also refuses a fifth Lead and overlapping paths of its own peer's Leads.

Once running, the same rules hold, split between the two devices:

- The paired device runs the Lead read-only, caps its Workers at six and depth at two, and lets it reach only its own Workers.
- Its report crosses the link as a Lead digest, and your device bounds it again if a sender left it whole, warning line included, to 350 tokens. Your device adds a `[Lead tier warning: ...]` line when the project is over its four Leads or the Lead's item `ownedPaths` overlap another Lead's lease. It does not refuse a digest, so you hear what the Lead has to say.
- A Worker of a Lead never reports to the Manager, even after its Lead is archived.
- A Lead whose work item is Completed frees its slot and lease even if its chat is not archived. A report sent with a completion reads `status: Done`.

A Lead on a paired device hands off like any Lead, by hand (`hand_off_orchestrator` from the Lead, or the hand-off dialog on that device) or automatically when its context fills (80%, forced at 92%). The successor runs on the same paired device and takes the Lead over:

- It keeps the Lead's item, `ownedPaths` lease and parent (your Manager), stays read-only, and the Lead's Workers move to it with their pending wakes. Mast makes the successor the Lead before any Worker moves, so no Worker is admitted past six and nothing from the subtree is heard outside it in between.
- It is counted once. The predecessor stops holding the slot and the lease at the same moment, so the four-Lead limit and the lease check give the same answer before and after, and a fifth Lead is still refused. Archiving the successor frees both.
- Its reports reach you as Lead digests under its own chat id, with the same 350-token bound and warnings. The predecessor no longer reports to you, but you can still read its chat through the link. Its Workers' reports go to the successor and never reach you.
- Repeating the same hand-off (the same idempotency key) names the same successor and changes nothing more. If Mast stops after the successor takes the Lead role but before the Workers move, the Workers stay under the predecessor until the hand-off is retried.

A hand-off needs the Lead to be on a build with this change; the Manager's device needs nothing new. Not yet covered for a Lead on a paired device: keeping the paired-device count across an engine restart (it is asked from the devices at every Lead launch, so a restart loses nothing, but a device that is down counts as it last did). A hand-off of a plain Worker that a paired Manager started still does not carry its remote parent.

Scheduled runs keep the firewall too. A scheduled run on an item inside a live Lead's slice is a child of that Lead and reports to it, not to the Manager; a scheduled run on any other item of the project reports to the Manager. Once the Lead is archived or its item is Completed, its slice's runs go back to the Manager. A scheduled run does not count against the Lead's six Workers.

## How often an orchestrator is woken

Worker reports, finished turns and other routine events are collected and delivered as one "Worker updates:" message at most once every 2 minutes per orchestrator (`WAKE_WINDOW_MS` in `crates/engine/src/orchestrator_wakes/core.rs`), and are held while you are using the chat, for at most 10 minutes. Every wake re-sends the orchestrator's whole context, so the window was raised from 45 seconds after the Nov 29–30 2026 token spike, when one coordinator spent a third of its turns on worker updates (plan artifact `f83291625e62efb0613c4ca8352ea0c9`). Approvals from autonomous workers still arrive at once. To wait for one worker sooner, use `wait_for_turn` on it.

## Queue wakes

When a project's work queue has a ready item and fewer than one queued worker is running, the Manager gets a **Work queue** line in its next update, naming the item. Start a worker on it with `create_chat` and that item's `workItemId`, or say why you are not starting it; the item is not offered again until it stops being ready and becomes ready again, except that an offer no worker answered is repeated once after each engine restart (the wake is held in memory) and, once three offers went unanswered, the next restart raises a Required Action for you. Check for an existing worker before starting one. An item whose worker is still working, or was active in the last 30 minutes without erroring, counts as running and holds the single queue slot; an item whose worker errored or has been idle longer is stalled, shown with its reason, and does not block the next offer. An item whose pull request has merged is done and is never offered; an item whose pull request status is not known yet is held until it is. An item can name prerequisites with `work_queue_set` (`prerequisites`, items of the same project). It then shows as waiting, with the prerequisite and why, and is not offered until each one is complete; entries behind it are still offered. Each item has a completion (`completion`): `reported` (the default) is met by a final handback, a merged pull request or a completed item, while `landed` is met only by a merged pull request, a person completing the item, or the engine's merge queue landing the item's change on its target branch, so a worker's report, passing tests and an agent marking the item completed are not enough. A person lands an item by completing it in its details, which also takes over a completion an agent made. A prerequisite that is not an item of the project, or that waits back on this item, keeps it waiting. A project with no Manager has one started by the queue instead. Users can pause this per project, from the Tracker's **Queue** or the Work queue section of the project's details.

The project's Manager manages the queue itself with `work_queue_read`, `work_queue_set` and `work_queue_pause`, and an admin chat can do the same for any project in its Space. `work_queue_set` places, moves or removes an entry (anchors must be queued in the same project) and can mark an item offloaded, so it reads blocked with a reason, until it is resumed. A Manager's pause and resume need a reason (an admin's is optional); the pause is recorded as the Manager's and shows with its reason beside the pause in the Tracker, cut to two lines there with the whole note on hover, and on the project page. A resume's reason is not kept. A Manager can lift only a pause a Manager set: a pause set by the user or an admin can be lifted only by a user or admin. Workers, other projects' Managers and a Manager that has handed off are refused, and the role is checked on every call.

## Tracker

The **Tracker** tab replaces Team. It shows ticket-first rows with linked chats and PRs, activity, and a stage track based on observed work. Expand a row for its chats. **Review PR** opens the review flow; **Merge…** opens the PR when available. Other chats and stale work appear in their own groups. When the project has queued work, a **Queue** lists it in queue order as the same rows the Tracker shows everywhere else, each with its position and state, **Up**, **Down** and **Remove**, plus a **Pause auto-start** toggle. A queued item appears once, in the Queue, whatever its stage. Not started and Building work that is not queued follows under **Not queued**, each row with an **Add** button. A queued item whose PR merged leaves the Queue for Done. An archive banner offers to archive finished workers.

The Tracker's sections sit under three labels: **Attention**, **Work** and **Maintenance**. Attention holds a **Needs You** section with one card per worker waiting on an answer, showing the question, the item, the device and an **Answer** button that opens the chat; it stays open while something needs you and does not follow the stage filter. Work holds the Queue, Not queued and the stage groups. Maintenance holds Cleanup, **Wake settings** (the wake switches, held events and **Deliver now**), Runs and the archive block. The stage meter and the stage filter chips stay above all of them.

Each section, such as the Queue, Runs, Not queued, a stage group, Stale and Other chats, has its own heading that collapses and expands it, and Mast remembers the choice across tabs and restarts. A section you have not touched shows its default: everything is expanded except Done with more than five rows, Stale and Other chats, which start collapsed. Your own toggle always overrides that default, so a Done list you expanded stays open however long it gets. A collapsed Queue hides its rows but keeps its heading, **Pause auto-start** and any paused or held notice, and says how many queued entries need you, counting only those the active filter would show.

## Start a review when testing finishes

A worker that finishes testing a commit reports it with `report_to_parent`: `text` as usual, plus `completion` with `testedSha` (7 to 64 hex digits) and `evidence` (what ran and what it showed). Mast then starts one reviewer chat on that commit, under the same work item and the project's Manager, and adds a "Review dispatched" line with the chat id to the report the Manager reads. The Manager wakes on the report as for any worker report, so no user message is needed. The line goes to the worker's parent chat, because that is where its reports go. The reviewer is started under the project's current Manager. Those are usually the same chat, since a Manager handoff moves the old Manager's active workers to the new one. They differ for a worker whose parent is another chat, or one that was archived or created with the old Manager as parent: its report, with the line, goes to that parent while the reviewer reports to the current Manager. If that parent is archived, the reviewer is still started and recorded, but the report fails to deliver, so hand off or unarchive the parent and report again to see the line.

One reviewer exists per work item and commit. Reporting the same commit again, a restart, or a report from a different worker on the item finds the same review instead of starting another. A new commit starts a new review. A reviewer that reports back does not start another. `completion` cannot be combined with `finalHandback`: report the commit first, then hand back. The record of each dispatch (item, commit, operation id, worker, reviewer chat, state) is kept in `review-dispatches.json` in the engine's data folder.

This only runs where one engine is the sole authority: once a workspace syncs through a server, Mast records the dispatch as blocked (owner: you) and starts nothing, so start the reviewer by hand. The reviewer starts on the Reviewer role default (else the Worker's Space default, else the host's default harness and model). When that default shares the implementer's model family and another family is signed in on the device, the reviewer runs on the other family instead, and the dispatch record keeps which reviewer ran, whether it was swapped, and why a same-family reviewer was used when no other family was signed in.

## Landing through the merge queue

The engine has a merge queue that lands a worker's tested commit on `main` or on a Lead's integration branch (`mast/int/<project>/<lead>`), one commit at a time per branch. A land merges the commit onto the branch's current head in a scratch worktree, folds the changelog fragment into that merge commit, builds and tests it, waits for an approving review of the commit, and only then moves the branch with a compare-and-swap. If the branch moved meanwhile, it merges and builds again instead of overwriting it. A rejected review, a failed build or a conflict leaves the branch alone and says why on the request.

What you see today: when the queue lands an item, every queue item that waits on it with the `landed` completion is released within a few seconds, without a pull request. Only a landing on `main` or on one of the project's own integration branches counts, and an archived item never counts as landed.

Reviews of a land prefer another model family than the implementer's (a Claude implementer is reviewed by a Codex or Antigravity reviewer when one is signed in). When only the implementer's family is signed in, the request records why, so you can tell a cross-family review from a fallback.

Every land attempt ends in one typed result for model statistics: the chat that did the work, the item, the tested commit, how it ended (landed, review rejected, build failed, conflicted, infrastructure failure, cancelled) and which harness, model and effort did the work, plus the reviewer. Only a landing, a failed build and a review rejection count for or against a model. Infrastructure failures, conflicts, cancellations and items whose model you pinned for an experiment are recorded as excluded.

The completion a worker reports with `report_to_parent` has a hook point that can submit a land request, but no project supplies a landing plan (repository, target branch, build command) yet, so nothing submits one on its own. Landing through the queue is not switched on.

## Autonomous workers: approval deadlines and stall wakes

A worker started by a Manager or Lead on an item whose task spec sets `requiredReport: true` is an **autonomous worker**. Nobody is watching it, so Mast keeps it moving and tells its Manager quickly. Chats you work in yourself are not autonomous: a chat without a parent, or a worker whose task does not require a report, behaves exactly as before. That means no approval deadline, the usual update batching, and auto-continue only when you turn it on.

- **Approvals reach the Manager right away.** When an autonomous worker asks for an approval, its Manager gets the update within a second instead of after the 120-second batch window or your 2-minute quiet period. It still waits while the Manager is mid-turn, while you have a message queued, or while you are typing in the Manager chat. The update says when the approval will be declined. If the worker runs in Ask mode, the update suggests relaunching it with `autoApprove: true` when the work is authorized. Launch, retry and replace authorized autonomous workers with `autoApprove: true` set explicitly. Leaving it out starts the worker in Ask mode.
- **Unanswered approvals are declined after 10 minutes.** The task spec's `approvalTimeoutSecs` changes this, and `0` turns it off. The prompt is answered No and the worker carries on. The approvals history shows it as denied by auto, and the Manager is told. Host-administration prompts such as `sudo`, `dnf` or a system `systemctl` change are never declined automatically: only you can answer them, in Needs You.
- **Stalled workers are reported, not stopped.** The Manager hears about a worker that shows as working but has produced nothing for 5 minutes with nothing running. It also hears about one that hit the same tool error three times in a row. A build may run for an hour, another shell command 20 minutes, and an MCP, file or web tool 4 minutes before its call is reported as long.
- **Auto-continue is on.** An autonomous worker that ends a turn with its item still open is nudged to continue, up to three times, even if the Manager's auto-continue toggle is off. If it still stops, the Manager is told at once.
- **Out-of-scope edits are flagged.** When a worker edits files outside its task's `ownedPaths`, its next report to the Manager lists them. Mast never reverts them; the Manager decides.
- **Completion reports carry token totals.** A report with `completion` ends with a `Tokens:` line: input (including cached), cached input, output, turns and tool calls, as recorded on the worker's device.

## Swap a worker to another provider

A Manager or Lead can move one of its workers with `swap_worker`: `chat` (the ID or a unique prefix of at least six characters for a worker it created or one on an item in its own item's subtree or project) and optionally a stable `idempotencyKey` (derived per turn when omitted), plus any of `harness`, `model` and `accountId` (a managed account of the target harness). Leave `harness` and `model` out to keep the worker's own. Mast starts a successor on the same item and keeps the old chat. It first tries to save the checkout as a task checkpoint under `refs/mast/wip/<itemId>`, including uncommitted and untracked files. If the checkpoint is saved, the reply and the successor's prompt include its commit. The worker's own workers and wakes transfer after the successor starts. Mast records an optional `reason` with the request.

- `when` is `after_turn` by default: the swap waits for the worker's running turn to end and the reply says `scheduled`. `when: "now"` interrupts the running turn first. That can cut off a tool call or an edit half way; the checkpoint only covers the files on disk, so use it when the worker is stuck or its provider is out.
- A chat is swapped once. A repeat, or a second request with other settings, returns the successor the first one started (`replayed: true`); to move the successor again, swap the successor.
- A new `model` resets the reasoning level and model options, which belong to the old model. A new `harness` always starts on that harness's default model unless `model` is given.
- Not for a Manager, a Lead or the assistant (they hand off through their own role), a chat on another device, or a chat that already has a successor or a pending hand-off.

**Hard-cap drain.** Mast also moves a worker by itself when its provider reaches its hard cap (Settings → Accounts → Quota caps, per provider). When a worker's turn ends and the provider's used share, counting what launches have reserved, is at or over the cap, Mast checks the other enabled harnesses: it swaps the worker only when a destination is known to have room under its own cap, so workers do not hop between full providers. The turn is never cut short, and a message you type is never held or moved by the cap. A chat already swapped, handed off, or swapped by hand is left alone, and the drain and `swap_worker` share one record per chat, so only one of them wins. The broker reads one login per provider, so the drain moves between providers, not between managed accounts of one. It does nothing until Mast has a quota reading for the provider (the first launch or a quota check takes one).

## One worker chat per item

Start a new worker chat for each item: pass `newChat: true` to `create_chat` so each item gets its own chat and a long earlier session is not reused. A worker chat belongs to one item. When it has reported, archive it (`archive_chat`, or `finalHandback` on its final report). This is guidance; Mast does not enforce it.

For autonomous Claude Code and Codex workers, reviewers and verifiers, Mast sets an auto-compaction window at 85% of the chat's effective window, whichever window is selected (the default 200k included). A Codex worker with no selected window uses the model's default window. Harnesses without a native compaction setting are unchanged. The compaction summary is prompted to preserve the base SHA and branch, owned paths, failing tests, review findings, the last build job ID and the next verification step.

Autonomous workers (a chat with a parent, on a work item) are swapped for a checkpointed successor on the same model when their context grows: Tier 1 clears old tool results at 40% of the window and swaps at 55%; Tier 2 at 55% and 70%. Replay pointers let the successor recover cleared outputs. Interactive chats (no parent) and standing-role chats such as the Manager never swap this way; a Manager hands off at about 250k tokens of context.

## Archive finished workers

A worker can explicitly relinquish its assignment with `report_to_parent`. Pass the final report as `text` and set `finalHandback` to an object with `assignmentGeneration` from `work_outline_read_current` and an `idempotencyKey` that stays the same on retries. Mast can archive the chat once the report is saved in its Manager’s transcript and the worker has no pending input, queued work, or open Required Actions. Set `keepChat: true` in `finalHandback` to keep the worker’s chat available. The final handback requires a worker and Manager on the same device. Editing or removing the queued report in the Manager chat cancels automatic archive for that handback.

On a big project the workers pile up. A worker is **finished** (`archivable: true` in `list_chats` / `get_chat`, with an `archivableReason`) when it is idle, has no open Required Actions, and any one of these holds: its item is completed; its linked PR is merged or closed; its **Ready to merge** was resolved; or it has been idle for more than 3 days with its item completed or archived.

- With **Archive workers after N days** on for a Space, a daily pass reconciles every chat the Tracker counts, including chats that predate the setting and chats assigned to items below an orchestrating chat's item. It archives a chat only when its work item is completed, the chat is idle with no open Required Action, and it has been quiet for N days. A merged PR, a resolved **Ready to merge** or idle time alone never archives a chat automatically; those chats still show "can archive" for the manual **Archive finished** action. An idle chat the pass would not archive shows "not auto-archived" with the reason, such as its work item not being completed. Complete the item, or archive the chat yourself.
- A coordinator archives finished workers it started with `archive_chat`. Pass `workers: true` to `list_chats` to see the workers in the project scope (chats under the project's worker destination) and archive those too.
- A chat that isn't finished is refused unless the call passes `force: true` and a short `reason`. The reason is logged.
- Archiving hides a chat; it can always be restored. The Tracker tab’s **Show archived (N)** lists archived workers, each with **Unarchive**.
- In the Tracker tab, **Archive finished (N)** lists the chats and asks before archiving them all. With three or more finished workers the tab says so.
- A coordinator never archives itself or chats outside its project.
- A worker's path lease lasts until its chat is archived or its item is Completed, not until the work is done, so archive finished workers to free the lease for the next one. Archiving a worker removes its worktree but keeps its `work/<slug>` branch (it may carry unmerged commits); delete the branch once merged, or finished workers' branches accumulate.

## Coordinator tips

- Don't block on one worker. A worker that runs tests in the background goes idle before it is finished, and one that pushes a checkpoint is not done either. The **Ready to merge** action is the real signal.
- Keep the coordinator thin. A long-lived coordinator with a huge context is the most expensive chat you have. Keep state in a doc in the repo. Mast hands a coordinator off by itself once its context reaches the Space's token limit (250,000 by default), so you do not need to restart it by hand.
- Put big or noisy work (screenshots, design rounds, long searches) in workers.
- Long Required Action details come back cut short. Use `read_chat` on the action's origin chat for the full text.

## Role colours

See [Roles → Colours](roles.md#colours).

## Prompts

Put the standing rules in the instructions on the coordinator's item, so every chat started from it inherits them. For example:

```
You are the coordinator for this project. Talk to me; delegate work.
- Create or find an item for each task, then start one worker chat per item with create_chat
  { workItemId, prompt, model, idempotency_key, wait: false }.
- Never wait on one worker in the foreground. Read the subtree for open
  "Ready to merge" actions.
- Only you merge, release and edit the handoff doc.
- Archive finished workers: when a worker you started shows
  archivable: true, archive it with archive_chat.
- Workers work on a feature branch in a git worktree, never on main.
```

Autonomous Tier-1 workers receive an operating protocol in their plan packet when they have a parent chat and their task requires a report. The coordinator can include the same guidance in the worker packet template below. Read pinned plans with `context_read_slice` using the plan's own heading anchor as the target (for example `plan#acceptance` works only if the plan has an "Acceptance" heading). For a state document outside the pinned plan, read only the relevant section with a bounded file read.

Use this template for autonomous worker prompts.

```
Goal: <one sentence>.
Files you own: <paths>. Don't edit anything else.
Done when: <tests pass / behaviour you can try>.
Work in a git worktree on branch <name>, and call bind_chat_worktree.
Read pinned plan sections with context_read_slice and read only the relevant
sections of state docs. For files over 300 lines, read by symbol or offset/limit.
Run git diff --stat before git diff.
If a subagent tool is available, use an Explore subagent on Haiku for grep-heavy
searches and bring back the conclusion.
Work only this item in this fresh chat; report unrelated work to me instead.
Commit early and push checkpoints. When finished, push, mark your item
completed and raise a Required Action "Ready to merge: <name>" saying
what changed, which tests you ran and what to try. Do not merge.
```

## Admin chats

An admin chat can do what you can do in the app, across one Space, so it can reorganise a workspace or change project process without you clicking through it.

**Granting.** Only you can grant it: right-click a chat (or open its Item tab) and choose **Grant admin for this Space…**. Pick a length (1, 4, 8 or 24 hours, or until revoked; 4 hours is the default) and, if you trust a cleanup run, **Skip bulk confirmations** (off by default). The chat shows a shield badge, "Admin · <Space> · 3h left", in its header and Item tab with a **Revoke** button. Revoking or expiry stops the chat at its next call, even mid-sweep. No agent tool can grant admin, and an admin can't grant it to another chat.

**What it can do, inside the granted Space only:** read, list and message any chat; archive chats; start chats on any item; rename, create, move, group, archive and restore items; set status, project flag, worker destination and "Convert to project"; add, edit and remove instructions directly; accept or dismiss instruction proposals; move chats between items; resolve Required Actions. These go through `work_outline_admin`.

**What it can't do:** touch another Space; write to Linear or GitHub; delete anything for good (it archives); change another chat's sandbox; read `<home>/.claude` or `<home>/.codex`. Admin doesn't widen the chat's own sandbox either.

**Safety rails.**
- Everything is attributed "by admin chat <title> (granted by <you>)", never as you. When an admin resolves a request, the note says so, so a worker whose rule is "only my answer counts" can tell the difference.
- One admin turn is one entry in Recent Changes (⌘Z undoes the latest), with each action listed.
- A call that touches more than 10 items runs nothing. It returns a preview and raises a Required Action, **Approve bulk change: …**. Resolve it yourself (an agent's resolve doesn't count); the admin then repeats the same steps with the confirm token (30 minutes, one use).

## Managers are read-only

A project Manager coordinates and does not edit or build. By default its runs are read-only and it can't start shell commands. Workers it starts use the resolved Worker default (the item's, then the project's, then the Space's; Sonnet when none is set) unless it names one. Managers, Leads and reviewers take their own role defaults the same way. A hand-off successor keeps its predecessor's config and only fills a missing model from its role default. A Manager chat made before this change picks up its role instructions on your next message to it. If the Manager lives on a device that hasn't updated, Mast asks you to update that device first.

You can turn this off per project with **Runs read-only** in the Manager's Settings tab (On by default). With it Off, the Manager runs with its chat's own sandbox and approvals, so it can run commands; the role instructions and the worker default model still apply. Turning it Off applies from the Manager's next run, never to a turn in progress: that turn keeps its read-only sandbox, and its command tool stays refused until the turn ends. Turning it On stops the Manager's commands at once. A steer that starts a new turn, a retry and a restart all follow the setting as it is when they run, and a hand-off successor follows it when it starts. Only you can change it: a Manager can't turn it off for itself, even when it is also your personal assistant. The personal assistant can change it for you with `mast_manage` (`setManagerReadOnly`), for any project it is not the Manager of.

The Settings tab of the project's Manager chat (open it from the **+** menu next to the chat's tabs) holds **Runs read-only**, **Worker model**, **Fallback chain** and **Hand-off log**; it is the one place to change them. **Manager worker model** picks the model the Manager starts its workers on when it names none (Default is Sonnet 5.5). Pick a harness, then one of the models that harness lists on the device that owns the project; the harness's own default is always offered, and a model you chose earlier stays shown even when the list no longer has it. Only you can change it, and a change applies from the Manager's next worker; workers already running keep theirs. **Manager hand-off log** lists the chats that have held the Manager role, newest first. A Manager hands off to a fresh chat at 80% of its chat's context limit (once it has checkpointed) and always at 92%. Those two percentages are fixed and not settings; the limit they apply to is the chat's Context Window choice. The personal assistant can set the worker model for you with `mast_manage` (`setManagerWorkerModel`). **Manager fallback chain** lists the harnesses and models the project moves to, in order, when its Manager runs out of credits or hits a usage limit; add, reorder and remove entries in the Settings tab. The Manager's role passes to a fresh chat on the first entry after the one it is on that is enabled on this device, and the old chat is archived. An empty chain leaves the Manager stopped, as before; when every entry is used up, the Manager chat says so and the project gets a Required Action. The personal assistant has no fallback chain.

## Try it

1. Make an item "Coordinator" with the instructions above.
2. Start a chat on it and ask: "Create two child items, 'Add a README badge' and 'Fix a typo', and start a worker on each. Don't wait for them."
3. Watch both appear under the item in the outline.
4. When a worker raises **Ready to merge**, open the Required Actions list and read it.
5. Ask the coordinator to merge it and resolve the action.
