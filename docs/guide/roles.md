# Roles

<a id="roles"></a>
Mast has six roles for the chats that work on a project:

- **Coordinator**: a standing chat on a project or item that dispatches Workers and can land code itself.
- **Manager**: a standing chat on a project that dispatches one Worker per item and reports to you.
- **Lead**: a role on an item inside a Manager's project that runs that slice of the work and reports to the role above it. Lead was called Item Manager in earlier versions; saved settings with the old name load as Lead.
- **Reviewer** and **Verifier**: leaf roles on one item that check its work and report to the item's nearest live Manager, Lead or Coordinator.
- **Worker**: an ordinary chat started to do one item's work.

Two more roles sit above projects: each Space can have a [Space Manager](#space-manager), and each device a [Mast Manager](#mast-manager).

<a id="surfaces"></a>
### Where roles appear

Roles show in the [outline](#outline) as a rail and label, in the [Set Role](#set-role) popover, in the [Details tab](#details-tab), in **Settings → Appearance → [Role colours](#colours)**, in the project's [Coordination](#project-coordination) picker, and on the Space Manager and Mast Manager rows.

<a id="hierarchy"></a>
### Hierarchy and routing

A Manager may have Leads under it, and a Lead may have its own Leads, down to three levels of chats below the Manager. A report or wake about an item goes to the deepest live Manager, Lead or Coordinator whose item is that item or encloses it. A role on the item itself counts. Should one item hold two such roles, the one with the greater role id is chosen, so the pick never depends on registration order. Reviewers and Verifiers are never routing targets. Ordinary chats outside any role are unaffected: their reports and wakes behave exactly as before.

<a id="coordinators"></a>
### Coordinators

A Coordinator starts with workspace-write access and its built-in Coordinator instructions. It dispatches Workers but takes no sub-roles: nothing can be set under it. Its role is shared with other devices in the Space. An older device that doesn't know the Coordinator role skips it when it reads the outline. A Coordinator launch forwarded to a device without Coordinator support is refused.

<a id="limits-and-completion"></a>
### Limits and completion

- A Lead's parent must be a Manager or Lead whose item encloses the Lead's item; a Coordinator can't be a parent.
- A role deeper than three levels below the Manager is refused.
- A Lead can have two sub-roles and six Workers.
- A project runs at most four Leads and Coordinators, at any depth.

An agent can't archive a Lead or Coordinator chat before its item is complete. When the item is marked Completed, its sub-roles and Workers move to the nearest live Manager or Lead above it (never a Coordinator), and so do their pending reports. The holder is told once to send its final status with `report_to_parent`, after which it can be archived. Reopening the item drops an unsent final-status wake, and the next completion tells the holder again.

## Project coordination

Open a work item's Details and expand **Project** to configure **Coordination**. It shows three cards, each saying what it starts:

- **Off**: you start each worker yourself. There is no standing chat and no extra row. This is the default when you mark an item as a project.
- **Manager**: starts a Manager chat that dispatches one worker per item and reports to you.
- **Coordinator**: starts a Coordinator chat that dispatches workers and can also land code itself.

The selected card takes its role colour along its edge (see [Colours](#colours)). From the keyboard, Tab to the cards and use the arrow keys to choose the next or previous one. Picking a card on an item that is not yet a project also makes it a project. Choosing **Manager** or **Coordinator** adds a launch row under the project in the outline. Select the row and send the first message, or right-click it and choose **Start Manager** to start its Manager or Coordinator. The Coordinator row's menu entry is also labelled **Start Manager** for now. A new Manager selection saves delegation as enabled.

For older projects with no saved mode, Mast treats a recorded Manager history as Manager with delegation disabled. The setting is synced with the project. Project blueprints carry the stored setting to new projects. Role chats and history belong to the original project.

Turning a project back into an ordinary item clears its Coordination setting, so marking it as a project again starts from its history: Manager if it has had a Manager, otherwise Off. If the item still has a running Manager or Coordinator when you mark it, Mast keeps that chat only when the mode you choose matches it; otherwise it tells you which mode to choose or to end the chat first.

Set coordination on the device hosting the Space. While a Manager holds the role, starts, or hands off, Mast keeps the project in Manager mode.

An authorized admin chat or the Personal Assistant can use `setProjectCoordination` with a project ID, a stable operation ID, and a mode such as `{"kind":"manager","delegate":true}` or `{"kind":"off"}`. The tool opens a Required Action unless it can verify the exact request in that chat. To authorize the change in chat, type `Set project coordination for PROJECT_ID to Manager with delegation.` and cite that message when calling the operation. After approving a Required Action, the chat retries the same operation.

## Set role

Right-click a work item and choose **Set Role…**, near the top of the menu. A popover opens beside the row and does not dim the rest of the window. It shows a card for each role, the chain the new role would report to, and how much context it starts with. Use the arrow keys or Tab to switch cards and Enter to start. Press Esc or click outside the popover to close it.

Choose **New chat** to continue in Start Chat, or **Existing…** to give the role to one of the Space's ordinary chats. If Mast would refuse the role, the popover shows the reason in place and Start stays off. A role is refused when:

- the item sits under a Coordinator: nothing can be set under a Reviewer, Verifier or Coordinator;
- its Workers would be deeper than three levels below the Manager, counting the chats that hold the roles, not the work items;
- the Lead above it already has two sub-roles, or six Workers;
- the project already runs four Leads and Coordinators.

A role whose chat has been archived is no longer live: the popover skips it, and the new role reports to the next live role above, as Mast does when it starts the role.

## Reviewer and Verifier

Besides its Lead or Coordinator, an item can have one **Reviewer** and one **Verifier**. Choose them in the Set Role popover; they sit on the second row of cards.

- A **Reviewer** reads the item's work and reports what it finds. It can run commands in its worktree, but it never commits, pushes, merges or rebases. It runs at most workspace-write and never wider than the role it reports to lets its chats run, whether started new, handed off to a successor, or given to an existing chat. A chat given the role with no settings of its own gets them capped on its first message. It never runs on Auto. Under a read-only Manager or Coordinator (not a Lead), a Reviewer runs read-only, so a Claude Code Reviewer there has no Bash or git and can only read files.
- A **Verifier** runs the item's builds and tests through the usual build slots and reports the results. It is never wider than the role it reports to lets its chats run, whether started new, handed off to a successor, or given to an existing chat, including that chat's first message. It runs on Auto only when that role does. Under a read-only Manager or Coordinator, it runs read-only and can't build; the Set Role card then says **Parent is read-only; builds unavailable**. Under a Lead it can still build, since a Lead's chats run up to workspace-write.

Each reports to the item's nearest live Manager, Lead or Coordinator, including one on the item itself. Its finished turns and its report go to that chat. Neither can change the status of the item it checks, or of anything under it; the role it reports to decides. They are leaf roles: nothing can be set under them, and they start no Workers or other chats. They do not count toward a Lead's two sub-roles or six Workers, or the project's four Leads and Coordinators. A second Reviewer or Verifier on the same item is refused with "This item already has a Reviewer" (or Verifier). Once the holder's chat is archived, the item can take a new one. To give either role to an existing chat, the chat must have no live Workers: Set Role doesn't offer a chat that runs Workers, and Mast refuses it with "This chat has live Workers". Finish or archive them first.

## Space Manager

Each Space can have one Space Manager, which you turn on and off. A chat holding the role has the same Space-wide powers as an admin chat for that Space only. It can organise the whole outline, archive any chat in the Space, read and message every chat there, start workers in any item outside a coordinated project, and set a project's coordination. An outline change to more than 10 items waits for your **Approve bulk change** unless you turn on **Skip bulk confirmation**. A chat that also has your admin grant uses the grant's settings.

The Space Manager never edits files or lands work. Its own runs and every worker it starts are read-only. It can still message chats that can write, because coordinating them is its job; read-only limits only its own runs and its workers.

While the role is on, the outline shows it with a magenta rail, "Space Manager · <state>" and an **SM** chip. The state reads starts when opened, starting, working, needs you, error, idle or handing off. With **Combine role chats with their item** on (the default), this sits on the Space's row, and with one Space that row is at the top of the outline. Clicking it opens the role's chat, and while that chat is open the entry is highlighted as the selection. The chat never appears as a separate row, and chats it started sit first under the Space. With the setting off, the Space Manager is its own row, first under its Space, with the same rail, state and chip, and the chats it started sit under it. Turning the role on creates a placeholder that reads "starts when opened". Clicking the placeholder starts the chat: the row reads "starting" until the chat exists, then the chat opens. Filtered and searched views leave the placeholder out. With the setting off, a held Space Manager row stays in a filtered or searched view when its own chat matches, for example when it needs you. With the role off, the Space row is plain.

Space settings → **Roles** → **Space Manager** holds the role's row. Off, it reads "Add a Space Manager" and its switch turns the role on. On, it reads "Space Manager · watching N projects" in magenta, with a grid of what the role does: Reports, Tidies, Read-only and Full Space rights. On, the row also offers:

- **Start the Space Manager** before the role has a chat, or **Open** once it has one;
- **Open Space status**;
- the **Skip bulk confirmation** switch, which is off by default.

**Open Space status** opens the Space status as a morning briefing:

- a headline that counts the asks waiting for you, the time since the status was last updated, and the summary;
- numbered asks, each with its action buttons and a chip naming its project. An action button sends the Space Manager's chat "<action> · <ask title> [<key>]". The chat opens once the message is delivered. If it can't be delivered, for example because the chat's engine is too old to take messages, a toast says why and offers **Open the Space Manager**.
- one row per project, with its state, coordination, latest digest or blocker, open actions, a 7-day activity sparkline and how many items are done. A project's chip opens it, and its role pill opens its Manager or Coordinator chat.

With the role off, the briefing says so. An unreadable status shows an error with **Retry**.

The Space Manager's chat has a **Details** tab. It shows the role and the chat's state at the top, then the Space's Required Actions. Next come the built-in Space Manager instructions, folded and read-only, then your Space root instructions. **All projects** lists the projects counted in "watching N projects", each with its coordination; clicking one opens it. **Coordination** comes last: a role tree with the Space Manager at the root, each project's Manager or Coordinator beneath it and their Leads below, joined by connectors in the role colours. Clicking a role opens its chat.

Turning the role off takes its rights away at the chat's next call, drops its pending wakes, and tells the chat once. Workers it started keep running. Turning the role on again starts with no chat and continues the same chain. A chat that ever held the role stays read-only. A Space hosted on an older device cannot start a Space Manager. A Space Manager needs a harness with a read-only mode, so Antigravity cannot hold the role.

The Space Manager reads its duties from built-in instructions placed ahead of your Space root instructions: report, tidy and coordinate. It keeps a **Space status** current, with one ask per topic and one line per project. It tidies the outline: it archives finished chats whose reports are in, completes items whose children are all done, merges duplicate Required Actions, and flags items idle for 14 days, closing them only with your approval. It routes requests that belong to no project and never does project work.

While the Space Manager is on and its chat is live, it gets a short digest of each report from a project's Manager or Coordinator. If that role has a live parent chat, the parent still gets the full report and the Space Manager gets a copy of the digest, even when the parent has worker reports turned off. A parent on a paired device gets the report through the peer link and the Space Manager still gets the copy. With no parent, or an archived one, the digest goes to the Space Manager alone. Digests that arrive together wake it once. A newer digest from the same project replaces the older one, takes the newer blockers, and stays Done if either digest said Done. Workers' events never reach it; it hears about a project only through that project's digest. Chats it starts itself report to it with `report_to_parent`; their turn ends, errors and other automatic events do not wake it. It cannot force an archive, so a chat with a running turn or an open question stays. With the role off, project reports go where they did before.

A Space status dated more than 5 minutes ahead is refused. If the Space status is more than 24 hours old and a digest or outline change has arrived since, the Space Manager is woken once to refresh it, at most once a day. An idle Space is never nudged.

## Mast Manager

The Mast Manager is one chat per device that oversees every Space. You designate it in the sidebar, or start one, and turn it on and off. Its rights come from the live designation, checked on every call, so a chat that has been cleared, turned off, handed on or archived loses them at its next call.

**Reach.** It reads every chat. Its own Space is the Personal Space it is filed in; a Mast Manager with no Space, or one filed in an ordinary Space, has none. In any other Space it messages only role holders: a Coordinator, Manager, Lead or the Space Manager. A message to a plain Worker, Reviewer or Verifier there is refused, and the refusal names who to go through: the nearest role holder above that chat, else the Space Manager, else you. The same rule covers interrupting a chat, answering its question and the first turn of a chat it starts there. Starting a chat there with a prompt is refused before the chat is created, so nothing is left behind. Other chats' reach does not change.

**Reports.** While the Mast Manager is on and its chat is live, each Space Manager's reports reach it as bounded digests, one per Space. In a Space with no live Space Manager, the project Managers' and Coordinators' digests go to it instead. Digests that arrive together wake it once, and a newer digest from the same sender replaces the older one. Worker and Lead reports never reach it. Only Spaces on this device report to it; digests from Spaces hosted on another device do not reach it. With the Mast Manager off, reports go where they did before.

**Instructions and directives.** It never changes another Space's instructions, directives or templates (importing a project template, or setting or applying an item's container template), nor whether an item inherits its parent's instructions. Such a change becomes an **Approve** Required Action in that Space, with the requested change in its detail, and nothing changes until you make it yourself. A change to one item is filed on that item. A Space-wide change, such as a Space root instruction, is filed on the Space's first top-level item; a Space with no open item is refused, and you are asked directly.

**Role instructions.** The Mast Manager's own role instructions come with its first turn after you start it, with its next turn after you make an existing chat the Mast Manager, and with a hand-off successor's first turn. They come once, not every turn.

**In the app.** The Mast Manager has the fixed card at the top of the Overview. When it is on and has a chat, the card shows the chat's title in the Manager colour, with an amber tag counting what needs you across all Spaces. One click on the card opens the chat. Hover its info icon to see its latest message, the oldest blocker in up to three Spaces and an Open chat button; hovering the rest of the card shows nothing, and clicking the icon does nothing. When it is off, the card says "Mast Manager is off" and links to Settings → General. When it is on with no chat, the card offers Start Mast Manager. While its chat is the open chat, the card is highlighted, carries a "Mast Manager · Current" badge and takes the Current session card's place. Settings → General, the first section in Settings, holds the Mast Manager switch. Below it is the chat that holds the role, with Open and Change chat… to pick another chat; with no chat, it offers Start Mast Manager.

## Outline

In the outline, a role's row shows its role with a slim rail along the left edge and a label, such as **MANAGER**, **LEAD** or **REVIEWER**, in the role's colour. The row itself is never tinted. Coordinator, Manager, Lead, Reviewer and Verifier rows always show their rail and label. A Coordinator, Manager or Lead rail follows whoever holds the role now: after a hand-off, or when Set Role gives the role to another chat, the earlier chat's row loses that rail. A Reviewer or Verifier row shows the role its chat holds now; a chat that no longer holds one keeps the Reviewer or Verifier it was launched as. An archived chat has left its item, so its row shows no Reviewer or Verifier rail.

Worker rows stay plain unless you turn on **Worker colour** (see [Colours](#colours)). A chat outside any project, and the Personal Assistant, have no role and stay plain.

<a id="combining"></a>
**Combine role chats with their item** (in the outline's view options, on by default): when it is on, a project's or item's role chat folds into the item's row, and that row draws the role's rail and label. The item's other children keep their order, with the role chat's own children first, and other chats on the item stay as their own rows. A role that has no chat yet shows as a placeholder row of its own and is not combined. The combined row keeps them while the role hands off to a successor, and a pin on the role chat carries to the successor. Reviewer, Verifier and Lead chats combine with their items the same way. With the setting off, each role chat is its own row under its item, as before. A pinned row keeps its pinned outline beside its role rail; a pinned chat with no visible role shows the pinned rail instead.

## Colours

In **Settings → Appearance → Role colours**, choose a highlight (a slim accent strip along the row edge) and border for each role: Coordinator, Manager, Lead, Verifier, Reviewer and Worker, plus pinned chats. Each role starts on a distinct theme colour. Use the theme defaults, choose a preset, or enter custom hex colours. Custom colours can have separate light and dark values. Turn on **Same for both** to share one value.

Choose **Off** to remove a border. A pinned role keeps its role highlight and uses the pinned border when enabled. The preview updates in the current appearance and flags similar highlights and low-contrast borders. A role's **Reset** clears that role's overrides; **Reset to defaults** clears all of them and turns the Worker colour off.

Worker rows stay plain by default. Turn on **Worker colour** in the Worker entry to give them a rail; the setting persists. Settings saved with the old Item Manager key load as Lead.

<a id="details-tab"></a>
## Details tab

Open the right pane beside a role chat (Manager, Coordinator or Lead) and choose **Details** to see that chat's work item. A strip in the role's colour runs along the header.

The tab is an accordion. **Required Actions** comes first, directly under the header, and **Coordination** comes last. Sections that need you open on their own: open Required Actions, a role that is blocked or failing, a Reviewer or Verifier with a review due, and child items waiting on you. Other sections fold to one line with a short summary, such as **Manager · 5 roles** or **0 open**. Click a section header to open or fold it. Mast remembers your choice for each item. If you fold a section while it needs you, it stays folded only until that need passes: the next blocker or request opens it again. Once a section no longer needs you, it goes back to your choice. **Expand all** and **Collapse all** in the tab header open or fold every section of the tab for this item; they don't change the Overview page. You can reply to or resolve a Required Action from its section without leaving the tab.

**Coordination**, at the bottom of the tab, shows the item's roles as a connector tree to three levels: the Manager, then Leads, then the Coordinators, Reviewers and Verifiers under them. Each node shows its role colour as an edge, its state and any blockers. The chat beside the tab is marked **this chat**. Click a node, or Tab to it and press Enter, to open its chat. Reviewers and Verifiers are the chats that hold the role on an item, set with Set Role, and the chats a role chat started in that role; chats started before Mast recorded launch roles don't appear. A Reviewer or Verifier is a leaf, one level under the role on its own item, or level with where that role would sit when its item has none. An archived holder leaves the tree.

If you leave the tab with an unsaved instruction edit, Mast asks before it drops the edit: **Keep Editing** or **Discard**. The chat item tab for a chat started under a role chat shows who it **Reports to**.
