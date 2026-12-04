# Directives

A directive is one current instruction you gave that should steer later work: the immediate focus, an ongoing task, a decision, or a temporary override of an instruction, such as "Desktop slots a–f; heavy cap 2 in a–d, 1 in e/f". Mast stores each directive once, with an id (`D-21`), a source and a state. When you change your mind, the new directive replaces the old one, and Mast takes the old wording out of every place it can reach, so a successor chat never reads both and guesses. Without this, a hand-off summary, a status record or a memory note keeps repeating a rule you reversed.

You never create a directive in a form. You state a rule in chat, and the chat (usually a Manager, Lead or coordinator) records it with `directive_propose`. You review what it recorded.

## What a directive is and where it comes from

Each directive has a kind, a topic such as `cargo.slots`, a scope (the whole Space, or one project and everything under it) and a source:

- **Your own message.** The agent cites a message you typed in its chat. Mast checks that the message is yours, not an agent's relay. It also checks that your words name the rule's subject, agree with its negation and include its slot letters and numbers, and that the citation does not widen the rule's scope. This is a word check, not an understanding of meaning. If the check passes, the directive is approved at once.
- **An agent's own words.** Nothing you said backs it, or the citation failed the check. It is in force **unapproved**, at the lowest weight, until you approve it.
- **Import.** Mast found the rule already written in a status record, an instruction or a memory note (see [Import existing rules](#import-existing-rules)). It is in force unapproved.

### Kinds

| Kind | Use it for |
|---|---|
| `focus` | The immediate focus for work. |
| `task` | An ongoing task. |
| `decision` | A decision you made (the default). |
| `override` | A temporary override of one instruction. It names the instruction it overrides, by id or by quoting its text. |

Directives recorded before this change may read `rule` or `preference`. They still show and still apply, but no new directive uses those kinds.

### Weights

When a directive and an instruction disagree, Mast ranks them, highest first:

1. An approved `override`. It beats the instruction it names until it lapses.
2. Instructions.
3. Approved `focus`, `task` and `decision` directives.
4. Unapproved directives. They never displace an instruction or an approved directive.

An unapproved `override` is shown but has **no effect** until you approve it.

### Lapse

Every directive carries the date it lapses, so every device agrees on it:

- A directive scoped to one item lapses when that item completes.
- Any other directive lapses one *directive lifetime* after you approve it (or, while unapproved, after it was recorded). The lifetime is 7 days unless you change it. **Renew** restarts it: the directive lapses one lifetime after you renew (pending: no button sends Renew yet).
- An `override` lapses 24 hours after you approve it, unless you set another time when approving. **Renew** makes it lapse 24 hours after you renew (pending). An override scoped to one item also lapses when that item completes.
- An agent can only pick its own item's completion, or a time within the lifetime.

#### The directive lifetime

You can set the lifetime, from 1 hour to 90 days, in three places. The most specific one wins:

1. A work item: applies to directives on that item and everything below it.
2. The Space.
3. Globally, for every Space.

With none of these set, the lifetime is 7 days. The setting in the app is pending. Until it arrives, ask a Manager or Coordinator in chat: it can set the lifetime only on your own message asking for that level and that length (for example "make directives last two weeks in this Space"); if your message is unclear it asks you to confirm. Everyone else, Leads, workers and reviewers included, can read the lifetime but not change it.

When you change the lifetime, every directive in force that is on the lifetime moves to its start plus the new lifetime. The start is when it was recorded, approved or renewed. A directive whose new date has already passed lapses. These keep their date:

- dates you set yourself;
- overrides (24 hours);
- directives that lapse with their item.

Every directive in force shows when it lapses, both in `directive_list` and in the block a chat reads.

While a paired device seen in the last 30 days runs an older Mast, new directives are recorded the older way (decisions only); the message names that device. Focus, task and override become available once it is updated. A device not seen for 30 days does not hold this back.

Labels count up across the whole Space. If two devices hand out the same number, the older directive keeps `D-21` and the other reads `D-21.` plus four characters of its id. Only you approve, edit, reject or retire a directive. No agent can, and no agent can turn off the review for its own proposals.

## In force, Proposed and Retired

| State | Meaning | What a successor is told |
|---|---|---|
| **In force** | Approved by you, or citing your own message. | Follow it. |
| **Unapproved** | An agent's proposal or a scanned rule. In force at the lowest weight until you approve it; an unapproved override has no effect. | Follow it where no instruction or approved directive says otherwise. |
| **Retired** | Replaced by a newer directive, lapsed, or retired by you. | "Ignore this wording wherever you see it." |

A directive that cites your message is approved at once, but you can **Undo** it until you accept it. Undo puts back anything it replaced. (Pending: closing the undo window just by looking at the row is not wired up yet, so a row stays undoable until you accept it or it lapses, including with Skip review on.) A replacement only takes effect once it is approved: an unapproved directive that lists what it replaces leaves the older one in force. When an approved directive has the same topic and scope as an older one, Mast never replaces the older one silently; offering that replacement on the card is pending.

Directives recorded before this change keep the older states: **Provisional** (cites your message, confirms itself after 24 hours) and **Proposed** (not in force, lapses unreviewed after 7 days; **Accept anyway** brings it back).

A replacement can be undone only until you approve it. While it is provisional or has confirmed itself by the clock, **Undo** rejects it and the older rule is back in force. Once you approve it (Confirm, Accept, Edit, Accept all, or choosing it in **Which holds?**) Mast offers no undo: **Retire** ends the replacement but does not bring the older rule back. To restore the older wording, ask the chat to propose it again as a new directive.

### Rules recorded before directive kinds

Directives recorded as `rule` or `preference` before this change wait for you to choose, once. Until you do, approved ones stay in force at approved weight and do not lapse on a timer, so nothing you relied on stops applying; one tied to a work item still ends when that item completes. One an agent proposed and you never approved is in force at unapproved weight and lapses 7 days after it was recorded unless you choose first. The card counts them as **Legacy rules**, and **Accept all** leaves them. For each one, choose:

- **Make instruction**: it becomes an instruction for the Space (or for its item), and the directive is retired. You can make it a Mast-global instruction instead; that needs every paired device on a Mast version that reads Mast-global instructions.
- **Keep as override**: it becomes an approved override that lapses in 24 hours, or at the time you set.
- **Retire**.

When Mast moves an older ledger to the new rules, your approved decisions keep their kind and lapse 7 days later (or when their item completes), and agent proposals keep the 7 days from when they were recorded. Nothing moves while a paired device runs an older Mast.

## Review what changed

While changes wait for you, Mast raises one **Hand-off contents** card per project in Needs you. It is an FYI card: it never banners, and Mast closes it when nothing is left to review. The full description of the card, its groups and its buttons is in [Respond to Needs you](needs-you.md#directive-review-cards). In short:

- **Confirm** or **Accept** approves a row. **Edit** approves it with new wording of up to 400 characters. **Undo** or **Reject** rejects it, which puts back anything it replaced, if the row was not yet approved. **Retire** ends an approved directive.
- **Accept all** approves exactly the rows the card showed. **Accept David's only** approves just the rows citing you and leaves agent proposals for later. **Review later** writes nothing.
- A row that moved while the card was open is not touched. If a row in the batch was replaced or expired while the card was open, that batch is not applied and the card says `N rows changed. Review again.` (N is the batch size). More than 64 rows go in chunks, so an earlier chunk can already have landed.
- **Accept anyway** appears on a proposal that lapsed after 7 days. It approves the row as if it had not lapsed.

**Open diff** opens a table comparing the last set you approved (before your first approval, the latest recorded set, or the empty set) with the set now: new, dropped and changed rows, with carried rows behind **Show carried**. For each row it lists the copies of that directive and what happens to each. A closing note, **What the successor was told**, states which rules are in force, which are proposed and which wording is retired. The same comparison is available from a project's **Directives** section, which also holds the **Skip review for changes citing David** switch.

If two statements contradict, **Which holds?** shows both and lets you pick. Picking a directive approves it, and it replaces the other side only if that is also a directive; nothing is said when the other side is a live instruction. Picking a live instruction or a note rejects the other side if that is a waiting directive. Only when nothing is waiting to reject does Mast write nothing and say "Edit it in Instructions".

### The 24-hour confirm and the 7-day lapse

- A row citing your message reads `confirms in 5h 12m`. At zero it becomes `confirmed automatically`. Confirming by the clock is not an approval: you can still **Undo** it afterwards. Mast posts one notice per project, "D-21, D-22 confirmed themselves after 24 hours".
- A proposal reads `not in force · expires in 6d 3h`. After 7 days it reads `lapsed unreviewed` and Mast posts one notice, "2 proposed directives lapsed unreviewed: D-12, D-13" (or "1 proposed directive lapsed unreviewed: D-12"). Nothing in force changes.

Both windows are fixed. The countdown is in your local time, and Mast re-reads the ledger when a window passes, so the screen cannot disagree with what a successor is told.

### Skip review for changes citing David

A project's **Directives** section has a switch, **Skip review for changes citing David (they confirm after 24 hours)**. While it is on, Mast raises no card and no confirm notice for rows that cite your own messages. They stay in force and confirm after 24 hours as before, and you can still undo them from the section. It never approves anything for you, and agent proposals and scanned rules still need your review. Only you can turn it on, and turning it off raises a card for rows that are still waiting.

## What happens at a hand-off

When the project's ledger has something to show, every successor chat gets the project's current directive list in its first prompt, whatever kind of hand-off it is: the dialog, `hand_off_orchestrator`, an automatic Manager or coordinator hand-off, a credit-limit continuation or a context swap. The list has In force (grouped into overrides, focus, tasks and decisions), Unapproved, Proposed (not in force) and Retired parts. A predecessor's summary and status are labelled history. In an automatic Manager or coordinator hand-off, and only while the project has a directive in force, the Decisions and Standing preferences of the status seed are replaced by a pointer to the list. A hand-off never waits for your review.

In the **Hand off to new chat…** dialog, the changes since your last approved set show above the summary with **Open diff** and an **Accept all** checkbox, checked by default. Confirming first approves what the dialog showed, then hands off, so the successor sees those rows in force. If that review fails the hand-off still goes ahead and says how many changes still need review. Unchecked, nothing is reviewed: your own cited rows stay in force as provisional, and agent proposals reach the successor as proposed. Cancel writes nothing. Details: [Hand off to a new chat](orchestrating.md#hand-off-to-a-new-chat).

A chat that is already running gets later changes with its next message: Claude and Antigravity take the new list in place, and Codex and Cursor get a "directive update" message. So does any chat hosted on a device that cannot read directive revisions yet.

## Copies are retired with the directive

A rule is often copied somewhere else: a Claude memory note, a status record, a plan, an instruction. A copy recorded against a directive is retired when the directive is, by the device that holds it. This only happens for a directive that was once in force, plus an imported or instruction rule that an in-force directive replaced. An agent's proposal that you never approved cannot retire anything.

- **Claude memory notes.** The device that owns the note adds `status: superseded` and related keys under `metadata:` in its front matter, one banner line at the top (`SUPERSEDED <date> by D-3: <new wording>`), and rewrites the note's line in `MEMORY.md` to end in `— SUPERSEDED by D-3`. The banner names the directive at the end of the replacement chain. A replacement you retired yourself counts as expired here: the banner reads `SUPERSEDED <date> by D-9 (expired): …`, the index line ends `— SUPERSEDED by D-9 (expired)` and the older rule stays retired. A directive that expired with no replacement gets an `EXPIRED <date>: <reason>` banner and a `— EXPIRED` index suffix. Nothing is deleted. Mast only touches `*.md` notes in the Space's own memory folders (the Space's folder and its `.worktrees/*`, plus any directory listed in `directive-memory-roots.json`), and only a note that matches the directive's wording. If you reject the replacement, the banner and the index line are put back. If you edited the note after it was bannered, Mast leaves it alone and the copy reads `edited since`.
- **Documents (artifacts, repository files).** Mast does not rewrite a document. It adds an owed update, `D-7 is replaced by D-3: replace '…' with '…'` (for an expiry, `D-7 expired (<reason>): remove '…'`), and the copy reads **doc owes an update**. The line reaches the automatic Manager hand-off prompt and the live-chat message, not every hand-off prompt. It goes away once a repository file or artifact stops holding the old wording, or when you press **Dismiss**; a document outside the repository is never re-read and clears only by **Dismiss** or a reversal. A reversed replacement owes the inverse edit, "D-7 is back in force".
- **Work Outline instructions.** Mast proposes an edit (the new wording in place of the old) or a removal, and nothing is approved automatically, so the instruction stays visible beside the retired directive until you decide or the proposal lapses. The proposal appears under Proposed instructions in Needs you. If you reject it the copy reads `dismissed` and is not proposed again. A proposal pending for 7 days is proposed once more, and a second lapse reads `dismissed`. An instruction that follows a child template cannot be changed this way; change the template's rule.
- **Live chats.** A running chat that does not take the list in place gets one message listing each retirement and what it still owes. At most 12 lines.

Each directive row shows the state of its copies: **retired**, **pending on** a device, **doc owes an update**, **refused**, **device not paired**, **N more not processed** and so on. **Dismiss** is offered where a copy cannot be retired (an owed update, a device that is not paired, copies past the 32nd, and an instruction copy you choose to leave, shown as **proposal pending in Proposed instructions**). Dismissing never changes a file. When a peer device does not understand directive retirement, its copies read **peer cannot retire**; update Mast there. The [runbook](../internal/directives-runbook.md) covers each state.

## Import existing rules

**Scan for directives** proposes the rules that already live elsewhere: the Decisions and Standing preferences of the project's Manager status (not a Coordinator status), live instructions from the whole Space, and Claude `feedback` and `project` notes in the memory folders of the device that hosts the project, imported at Space-root scope. On a project the button is in the **Open diff** view (disabled for a device without directive retirement), and in the Directives section only while it is empty or the item is not a project. Everything arrives as **Proposed**, so nothing changes for a running chat until you accept. When every waiting row came from a scan of status or notes the card is titled `Import N directives`; a scan that also finds live instructions raises the ordinary **Hand-off contents** card. A scan is safe to repeat: it adds only what is missing, and a rule you rejected is not proposed again. A rule that lapsed unreviewed is proposed again as a new row by the next scan. **Which holds?** pairs are computed for every proposed directive against other directives and live instructions.

## Directives for sub-projects

A directive about one sub-project's work belongs in that sub-project's set, so its Manager and workers see it and the upper project's list stays short. When the Manager of a project with sub-projects records a directive, it names the sub-project with `target`, or keeps it in its own set with a one-line reason when the directive is about managing the sub-projects' Managers. If it names neither and the directive mentions an item below or uses a topic only one sub-project uses, Mast asks it to choose; nothing is recorded until it does.

To move an existing directive down, the Manager proposes a route. The directive stays in force where it is, and the **Directive changes** card shows it with **Move** and **Keep here** (the card counts these under "Route to sub-projects"). **Move** keeps the directive's label and history and moves it into the sub-project's set; a decision or task then lapses when the item it was moved to completes. **Accept all** applies every waiting move. Routing only goes down the tree: a sub-project's Manager asks the Manager above, and it may not replace a directive of a project above it unless that directive was proposed for routing to its project.

A Manager's hand-off lists each sub-project with directives in force, with counts only (how many, how many came from you, how many lapse within a day).

## When the list is too long

A hand-off groups the list by kind: overrides in force (each naming the instruction it overrides and when it lapses), focus, tasks and decisions, then unapproved rows, proposals and retired wording. Unapproved rows are never listed under In force. A hand-off shows at most 40 entries and 6,000 characters. Overrides, focus and tasks are always shown; proposals and then unapproved rows are cut first, each with its own count, and then the oldest decisions collapse into a count. When anything is left out, Mast adds a note to the prompt and raises a notice in Needs you, "The directive list is too long to show in full. Consolidate it." Retire or merge directives until it fits. A set of more than 60 entries is not recorded as a revision at all.

## Which wins

When sources disagree, every chat is told this order, highest first:

1. Runtime safety.
2. Your latest message in that chat (that chat only).
3. An approved override, for the instruction it names, until it lapses.
4. Mast-global instructions.
5. Space instructions.
6. Work-item instructions (the more specific item wins).
7. Approved focus, task and decision directives.
8. Unapproved directives.
9. History (summaries, status docs, notes, plans), for facts only.
