# Directives

A directive is one rule, decision or preference you stated that should steer later work, such as "Desktop slots a–f; heavy cap 2 in a–d, 1 in e/f". Mast stores each directive once, with an id (`D-21`), a source and a state. When you change your mind, the new directive replaces the old one, and Mast takes the old wording out of every place it can reach, so a successor chat never reads both and guesses. Without this, a hand-off summary, a status record or a memory note keeps repeating a rule you reversed.

You never create a directive in a form. You state a rule in chat, and the chat (usually a Manager, Lead or coordinator) records it with `directive_propose`. You review what it recorded.

## What a directive is and where it comes from

Each directive has a kind (`rule`, `decision` or `preference`), a topic such as `cargo.slots`, a scope (the whole Space, or one project and everything under it) and a source:

- **Your own message.** The agent cites a message you typed in its chat. Mast checks that the message is yours, not an agent's relay, and that your words really state the rule, with the same slot letters, numbers and negations. If the check passes, the directive is in force at once.
- **An agent's own words.** Nothing you said backs it, or the citation failed the check. It is a proposal and is not in force.
- **Import.** Mast found the rule already written in a status record, an instruction or a memory note (see [Import existing rules](#import-existing-rules)). It is a proposal.

Only you approve, edit, reject or retire a directive. No agent can, and no agent can turn off the review for its own proposals.

## In force, Proposed and Retired

| State | Meaning | What a successor is told |
|---|---|---|
| **In force** | Approved by you, or citing your own message. | Follow it. |
| **Provisional** | Cites your message and is in force, but you have not looked at it. It confirms itself 24 hours after it was recorded unless you undo it. | Follow it. |
| **Proposed** | An agent's proposal or a scanned rule. Not in force. | "Proposed, NOT in force": do not act on it. |
| **Retired** | Replaced by a newer directive, expired, or retired by you. | "Ignore this wording wherever you see it." |

A proposal that nobody reviews lapses after 7 days. It never takes effect, and **Accept anyway** brings it back. A directive can also expire by itself: when an item completes, or at a set time.

Replacing works both ways. If the directive that replaced another is rejected, the older one is back in force.

## Review what changed

While changes wait for you, Mast raises one **Hand-off contents** card per project in Needs you. It is an FYI card: it never banners, and Mast closes it when nothing is left to review. The full description of the card, its groups and its buttons is in [Respond to Needs you](needs-you.md#directive-review-cards). In short:

- **Confirm** or **Accept** approves a row. **Edit** approves it with new wording of up to 400 characters. **Undo** or **Reject** rejects it, which puts back anything it replaced. **Retire** ends an approved directive.
- **Accept all** approves exactly the rows the card showed. **Accept David's only** approves just the rows citing you and leaves agent proposals for later. **Review later** writes nothing.
- A row that moved while the card was open is not touched. If anything changed, nothing is applied and the card says how many rows changed; review again.
- **Accept anyway** appears on a proposal that lapsed after 7 days. It approves the row as if it had not lapsed.

**Open diff** opens a table comparing the last set you approved with the set now: new, dropped and changed rows, with carried rows behind **Show carried**. For each row it lists the copies of that directive and what happens to each. A closing note, **What the successor was told**, states which rules are in force, which are proposed and which wording is retired. The same comparison is available from a project's **Directives** section, which also holds the **Skip review for changes citing David** switch.

If two statements contradict, **Which holds?** shows both and lets you pick. Picking a side approves it and replaces the other when the other is a directive. If the other side is a live instruction, Mast tells you to edit it in Instructions and writes nothing.

### The 24-hour confirm and the 7-day lapse

- A row citing your message reads `confirms in 5h 12m`. At zero it becomes `confirmed automatically`. Confirming by the clock is not an approval: you can still **Undo** it afterwards. Mast posts one notice per project, "D-21, D-22 confirmed themselves after 24 hours".
- A proposal reads `not in force · expires in 6d 3h`. After 7 days it reads `lapsed unreviewed` and Mast posts one notice, "2 proposed directives lapsed unreviewed". Nothing in force changes.

Both windows are fixed. The countdown is in your local time, and Mast re-reads the ledger when a window passes, so the screen cannot disagree with what a successor is told.

### Skip review for changes citing David

A project's **Directives** section has a switch, **Skip review for changes citing David (they confirm after 24 hours)**. While it is on, Mast raises no card and no confirm notice for rows that cite your own messages. They stay in force and confirm after 24 hours as before, and you can still undo them from the section. It never approves anything for you, and agent proposals and scanned rules still need your review. Only you can turn it on, and turning it off raises a card for rows that are still waiting.

## What happens at a hand-off

Every successor chat gets the project's current directive list in its first prompt, whatever kind of hand-off it is: the dialog, `hand_off_orchestrator`, an automatic Manager or coordinator hand-off, a credit-limit continuation or a context swap. The list has In force, Proposed (not in force) and Retired parts. A predecessor's summary and status are labelled history, and the Decisions and Standing preferences of a Manager or Coordinator status are replaced by a pointer to the list. A hand-off never waits for your review.

In the **Hand off to new chat…** dialog, the changes since your last approved set show above the summary with **Open diff** and an **Accept all** checkbox, checked by default. Confirming first approves what the dialog showed, then hands off, so the successor sees those rows in force. If that review fails the hand-off still goes ahead and says how many changes still need review. Unchecked, nothing is reviewed: your own cited rows stay in force as provisional, and agent proposals reach the successor as proposed. Cancel writes nothing. Details: [Hand off to a new chat](orchestrating.md#hand-off-to-a-new-chat).

A chat that is already running gets later changes with its next message: Claude takes the new list in place, and Codex and Cursor get a "directive update" message.

## Copies are retired with the directive

A rule is often copied somewhere else: a Claude memory note, a status record, a plan, an instruction. A copy recorded against a directive is retired when the directive is, by the device that holds it. This only happens for a directive that was once in force. An agent's proposal that you never approved cannot retire anything.

- **Claude memory notes.** The device that owns the note adds `SUPERSEDED` to the note's front matter, one banner line at the top, and rewrites the note's line in `MEMORY.md` to end in `— SUPERSEDED by D-3`. The banner names the directive at the end of the replacement chain. If that one expired, it reads `superseded by D-9 (expired)` and the old rule does not come back. Nothing is deleted. Mast only touches `*.md` notes in the project's own memory folder, and only a note that matches the directive's wording. If you reject the replacement, the banner and the index line are put back. If you edited the note after it was bannered, Mast leaves it alone and the copy reads `edited since`.
- **Documents (artifacts, repository files).** Mast does not rewrite a document. It adds an owed update, "D-3 supersedes D-7: replace '…' with '…'", to the next hand-off prompt, and the copy reads **doc owes an update**. The line goes away once the document stops holding the old wording, or when you press **Dismiss**. A reversed replacement owes the inverse edit, "D-7 is back in force".
- **Work Outline instructions.** Mast proposes an edit (the new wording in place of the old) or a removal, and nothing is approved automatically, so the instruction stays visible beside the retired directive until you decide. The proposal appears under Proposed instructions in Needs you. If you reject it the copy reads `dismissed` and is not proposed again. An instruction that follows a child template cannot be changed this way; change the template's rule.
- **Live chats.** A running chat that does not take the list in place gets one message listing each retirement and what it still owes. At most 12 lines.

Each directive row shows the state of its copies: **retired**, **pending on** a device, **doc owes an update**, **refused**, **device not paired**, **N more not processed** and so on. **Dismiss** is offered where a copy cannot be retired (an owed update, a device that is not paired, copies past the 32nd). Dismissing never changes a file. When a peer device does not understand directive retirement, its copies read **peer cannot retire**; update Mast there. The [runbook](../internal/directives-runbook.md) covers each state.

## Import existing rules

**Scan for directives** in the Directives section (and the Space root's) proposes the rules that already live elsewhere: the Decisions and Standing preferences of a Manager or Coordinator status, live instructions, and Claude `feedback` and `project` notes in this device's memory folder for the Space. Everything arrives as **Proposed**, so nothing changes for a running chat until you accept. It raises an ordinary card titled `Import N directives`. A scan is safe to repeat: it adds only what is missing, and a rule you rejected is not proposed again. A rule that lapsed unreviewed is proposed afresh on the next scan. Scanned pairs that look contradictory show as **Which holds?**.

## When the list is too long

A hand-off shows at most 40 entries and 6,000 characters. Rules and decisions are always shown, the oldest preferences collapse into a count, and proposals are cut first. When anything is left out, Mast adds a note to the prompt and raises a notice in Needs you, "The directive list is too long to show in full. Consolidate it." Retire or merge directives until it fits. A set of more than 60 entries is not recorded as a revision at all.
