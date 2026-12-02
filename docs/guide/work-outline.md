# The Work Outline

The outline arranges a project's chats under work items. An item can be a workstream, a ticket, a PR or an investigation. Every key, menu and rule is in the [reference](../work-outline.md). This page covers what you use every day.

New chats get a work item automatically. A chat started from an item, a child
chat, or a side chat keeps its existing work ownership. Folderless chats appear
in the host device's **Personal** Space, with a separate working directory for
each chat. An automatically created item's title follows its original chat
until you rename the item yourself.

Choose **Hand off to new chat…** from a chat's menu to continue its work in a
fresh conversation. This works for solo chats too. Older chats without an item
get one as part of the handoff.

## Overview

Overview now occupies the left column beside your chat. Search, repository and
attention filters apply to the outline. The open
chat remains reachable above the filter, even when it falls outside the scope.
Click a chat or press Enter to open it in the main workspace; arrows only move
the navigation selection. Work Item Details, Required Actions and Inbox open in
the workspace without mounting a second live chat.

The Space selector scopes the outline. The **Personal assistant** and
**Current session** cards stay available outside that Space and the outline's
search and filters. Overview highlights pinned chats and shows them first
among their siblings, above sibling work items. Collapsing the row that directly contains a pinned chat keeps
that chat visible; its other children collapse as usual. Collapsing a row
further up hides the whole branch, pinned chats included, and expanding it
shows the pin again under its still-collapsed row. Turn on **Pinned items are
always visible** in Settings → Appearance (off by default) to keep pinned chats
at any depth listed directly under the outermost collapsed row. A lone chat folded into its
work item's row counts as that item, so it follows the item's parent. The
**Scheduled** section sits under the outline. Search the command palette to
open an archived chat, or use **Settings → Archived** to restore it.

On a narrow window the column floats over the workspace. Choosing a destination
or clicking outside closes it. Expanding the window restores the saved sidebar
width and collapsed preference.

If you previously used the Sessions tab, Mast opens Overview on upgrade and
keeps your saved sidebar width, collapsed state and pins. The upgrade discards
local custom sections and their memberships. Overview ignores custom sections
from older synced clients. Use Work Outline groups to organize chats in Overview.

## Items

- **New item:** click the toolbar button for the full dialog: title, Space, parent work item, description, status and placement. For quick inline creation, use `⇧⌘I` or `N` (a sibling), or `⇧N` (a child), type the title and press Enter.
- **Rename:** `F2` or `R`.
- **Move:** `⇧↑` / `⇧↓` reorder, `⇥` / `⇧⇥` indent and outdent, or drag and drop. Dropping a chat on an item puts the chat in it.
- **Status:** Pending, Active or Completed, from the row menu. An item with open Required Actions shows **User Action Required**, and the count rolls up to its parents.
- **Archive:** `⇧⌘A`. Nothing is deleted when you restructure.

## Item pages

An item's details page is a stack of sections, each with a header that always shows its name and a few summary chips (counts, a date, a state), so you can read a closed section without opening it. Sections are grouped Work (Required actions, Chats, Items, Queue, Waiting), Models, Context (Description, Instructions, Directives, Artifacts, Documentation, References, Integrations) and Project (Project, Manager, Execution, Container template, Re-sync). Click a header to open or close its section, or use **Expand all** and **Collapse all** beside the action buttons. Mast remembers your choice per kind of item (Space root, project, plain item) on this device, so a section you close stays closed on every project. A section stays open while something in it needs you: Required actions while a request is waiting, and any section while you are editing in it.

The **Models** section lists the launch roles (Worker, Reviewer, Verifier, Lead, Manager, Coordinator, and the Assistant on the Space root). Each row shows the model, effort and context window with a badge for where it comes from: this item, the project, the Space, Auto or built-in. Click a value to edit that role: each field is Inherit, Auto (not yet selectable) or a value, and Save sends only the fields you changed. Escape, a click outside or Cancel closes the editor without saving. This is the only place these defaults are set; a Reviewer or Coordinator uses its own row and never the Worker's, and with nothing set Worker, Reviewer and Coordinator start at a 200K window. The context window applies to launches on any harness whose model lists a window option (Claude Code, Codex, Antigravity); on the others the launch starts without one. The Space root also shows when model prices were last synced. A row can carry a suggestion built from your own past runs: it names the model, effort or window, how many runs support it and how confident Mast is. A suggestion drawn from every project in the Space says "from all projects". **Accept** writes it as the setting, and **Dismiss** hides it until new runs change the evidence. A row reads "collecting" until there are enough runs, and a device running an older Mast shows no suggestions.

**Upgrading saved defaults.** When Mast reads the Work Outline, it fills an unset Models field from the corresponding saved Space model or worker window, or from the project's former Manager **Worker model** setting. Saving one field overrides that legacy value for upgraded peers. For example, saving **Inherit** for the project Worker model makes new readers look to the next level for the model. The former Manager setting stays in storage. Older peers can still display it or use it again when resolving the launch. Upgrade all participating peers together so edits, snapshots, live updates, launches and retried edits agree across devices.

## Instructions

An item can carry instructions. A chat started in it gets, in order, the Space's instructions, its parents' instructions, then its own. Turning off inheritance on an item starts a new boundary, but the Space's instructions still apply.

- Edit them in **Work Item Details** (`↩` on the row, or `⌘I`). They only save when you click **Save**.
- Type `/` in the editor to pick a skill.
- If you change the instructions after a chat has started, the chat shows **Instructions changed**. Click **Compare**, then **Apply** to use the new ones from the next turn. Codex asks to start a fresh session.
- Agents can propose instructions, but only you can accept them.
- Rules, decisions and preferences you state in chat can also be recorded as directives, which replace each other instead of piling up. A chat gets the project's directive list after its instructions, in the same envelope, so a new chat or a chat after a hand-off never reads a rule you retired. See [Hand off to a new chat](orchestrating.md#hand-off-to-a-new-chat).
- A project's **Directives** section (after Instructions, closed until you open it) shows the project's directives: what is in force, what waits for your confirmation and what is only proposed. A row you did not write yourself needs your review before it is in force; one that cites your own message is in force at once and confirms itself after 24 hours unless you undo it, and an unreviewed proposal lapses after 7 days (**Accept anyway** brings it back). Each row offers **Confirm**, **Edit**, **Undo**, **Reject**, **Retire** or **Accept anyway** as its state allows, and the first four rows show until you click **Show all**. Retired rows sit behind **Retired**. **Open diff** shows what changed since the last set you approved. If two statements contradict, **Which holds?** lets you choose. A retired directive's copies show their state, with **Dismiss** where one cannot be retired. **Skip review for changes citing David** stops the review card for changes citing your own messages; they stay in force and still confirm after 24 hours. **Scan for directives** proposes directives from this device's instructions and notes. The Space root has the same section for Space-wide directives.

## Start Chat

Press `⌘↩` on an item (or click **Start Chat**). The dialog has the prompt, the agent, model, reasoning and approval pickers, and where the chat runs (the Space folder, an existing checkout, or a new worktree). Nothing starts until you click **Start Chat**. The model and reasoning start from the role's default for that item (the item, its project or the Space), and a line under the pickers says where they came from; change either and it reads **Chosen here**.

## Swarm

A project's Details has a **Swarm** section, collapsed until you open it. It shows:

- **Active Leads**: each running Lead and the item it leads, as in progress or handing off. Lead digests are not available yet, so a Lead never shows blocked or done, and the section says so.
- **Living Docs**: how many docs are fresh, owed an update, drifted or waiting for review, and which ones need attention. It reads the project's owner device, and says "No Living Docs recorded" when there are none or "Living Docs unavailable" when the read fails.
- **Quota and token burn**: each provider's fullest usage window, from the quota broker. Token burn is not available yet, and the section says so.
- **Verification matrix**: the REQ rows of the project's pinned plan with the tickets, commands and docs mapped to each. It says when there is no pinned plan or the plan has no requirements.

Each time you open it, Mast reads quota, the project's Living Docs and its pinned plan again; while closed it reads nothing. The Overview list never reads any of this.

## Required Actions

Agents ask for decisions on their item. Open **Required actions** in the outline toolbar to see all of them, oldest first.

- Pending instruction proposals appear here with a **Review proposals** button and count toward the **Required actions** pill in Overview. They also count toward the status light’s Input state and the Dock badge. Mast raises notification banners for requests only.
- Click an option card or the recommended option's **Choose** button to send your choice and resolve the request.
- Use **Details** or **Hide details** to show or hide the request's context.
- **Reply & resolve** sends your answer to the chat as a message and resolves the request.
- **Resolve** closes it without messaging the chat.

Mast notifies you when an item goes from no requests to some.

## Sidebar rows

In the sidebar, work items and chats have separate two-line rows. Work items use a folder icon and a stronger title; chats use a speech bubble and sit beneath their item with tree guides. The title is on the first line, with status and other metadata below it. Click anywhere on an entry to open the item or chat. Metadata is informational; open the item or chat to act on it. The disclosure arrow expands or collapses children. Hover over truncated text to read the full value.

Press `⌘I` on an item row to open its Details.

## Manager row

Every live (not archived) project shows a **Manager** row first among its children, in the sidebar and the outline. Manager rows and pinned chats use two different colors from the active theme. A pinned Manager keeps the Manager color and adds the pinned color as its outline. Before the Manager has a chat, the row is a placeholder reading "Starts on your first message", and nothing is running. Click it to open Start Manager, the Start Chat dialog for the project. Sending the first message creates the Manager chat under the project on the Space's device.

The chat is created hidden, the way a replaced Manager chat is hidden, and becomes the Manager only after your first message is queued and saved. Until then it appears in no list, takes no other message, and the row keeps offering Start Manager. If a start is interrupted before then, the next one makes a fresh chat, and the abandoned one stays hidden; a Create New worktree the interrupted start created and recorded is reused by the next start with the same name. If the interruption came before Mast recorded it, Mast refuses the folder as not its own, and you recover by starting again with the existing checkout selected instead of Create New. If a start is interrupted after the message was queued, the next start makes that chat the Manager and tells you the Manager already started and your new message wasn't sent, so the dialog keeps your text. From then on the row shows the chat's title, with its model beside it, and opens it; the row reads "Manager" only while there is no chat or its title is blank, and it stays in the same place when the chat is later replaced. The Manager chat appears only in its row, even if it is moved to another work item, and it cannot be deleted from the session menu.

A second start while the Manager exists is refused with the same message, so repeated clicks or retries never create two. A retry of the same attempt returns the same chat. The placeholder is left out of searches and the "Needs interaction" and similar filters, which show only the paths to chats that match; a Manager chat that matches still shows in its row. Starting a Manager needs an owning device that supports `standing-role-launch-v1`.

## Work queue

A project's Details has a **Manager** section. It shows the current Manager chat and whether it is running or handing off, whether it runs read-only, the model its workers start on (set in Models) and its fallback chain (change read-only and the fallback chain in the Settings tab of the Manager's chat), and the holder history, newest first. **Open Manager chat** goes to it.

- **Use Existing Chat** (vacant slot): pick an ordinary chat of the Space, not a worker and not one that holds or held a Manager role. It becomes the Manager, keeps its transcript, and gets the Manager's instructions on its next turn. A second click on the same chat changes nothing, and a project that already has a Manager refuses it: hand that one off instead.
- **Hand Off** (occupied slot): confirm, and a successor starts at once in the same slot and takes the workers, wakes and Manager status, even when the current Manager is out of credits or context. The previous chat is archived and appears in the holder history.

These controls are for you at the app (**user path only**). A parent Manager's agent cannot adopt a chat or hand off a descendant's Manager yet; a personal assistant can adopt through `mast_manage` (`AdoptManagerChat`), since it acts as you.

Every project has an ordered **work queue**. On an item inside the project, choose **Add to project queue** in its details. On the project, the **Work queue** section lists the queue with each entry's state (ready, running, blocked or done) and has **Up**, **Down** and **Remove**. When a ready item is at the front, the project's Manager is offered it: a project with no Manager has one started with that item as its first message, and a running Manager gets a wake. **Pause auto-start** stops offers for the project. See the [reference](../work-outline.md#project-work-queues).

## Undo

`⌘Z` undoes your last outline change and `⇧⌘Z` redoes it. Undo is kept in memory for this session and only covers changes you made in the UI, not ones an agent made. If the item changed since, Mast refuses and says nothing was changed. **Recent Changes…** in the row menu lists them.

## Try it

1. Make two items, "API" and "UI". Press `⇧↑` / `⇧↓` to reorder them, then `⇥` to nest "UI" under "API".
2. Add an instruction to "API", then start a chat in "UI". Open its **Effective instructions** in Details and see the inherited line.
3. Press `⌘Z` to undo the nesting.
4. Ask the chat to create a Required Action ("ask me which database to use") and answer it with **Reply & resolve**.
5. Press `⌘I` on a one-chat row.
