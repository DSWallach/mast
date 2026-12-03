# Respond to Needs you

Open **Needs you** to see requests from chats. Cards show the request, its origin and any supporting detail, links or facts. The Item tab also shows requests for that item and its descendants. Read the linked work before deciding. The composer queue shows messages awaiting delivery to the harness. Automated continuations and worker updates are delivered through Mast’s background queue.

Requests can be questions (**ask**), reviews, approvals, choices, handoffs, or notices. Priority controls ordering; notices are informational. Depending on the kind, a card offers an inline reply, options and **Other…**, **Approve** / **Decline**, or **Approve** / **Request changes**. **Dismiss** is available on cards. A reply or decision is relayed to the requesting chat and resolves the request. On a focused choice card, keys `1`–`9` select an option.

Handoff cards can link a branch, diff or PR and show test facts and PR status. A Space can automatically resolve a linked handoff when its PR merges; local merges still need manual resolution.

## Directive review cards

While directive changes wait for your review, Mast raises one **Hand-off contents** card for the project. It is an FYI card: it never banners, it counts in Needs you like any open request, and it has no Approve, Decline or Dismiss. Mast closes it when nothing is left to review; you never resolve it yourself.

The card is titled with the generation it compares from (`Hand-off contents: generation 7 → now`; plain `Hand-off contents` when nothing was approved yet, and `Import N directives` when every waiting row has an import source (a scan that also finds live instructions gets the ordinary card)). Chips count what is new, dropped, changed and carried, and `K hand-offs merged` shows how many hand-offs the comparison spans. A strip under the title says when your cited changes will confirm themselves, in your local time, and that agent proposals are not in force until you accept them.

Rows are listed under **New**, **Dropped** and **Changed**. Each shows its id, its wording (a replaced wording struck through, and `superseded by D-3` on a dropped row), its kind, topic, state, source, the number of copies still to retire and a countdown: `confirms in 5h 12m` for a change citing you, `expires in 6d 3h` for a proposal. A row offers only what Mast accepts for it:

- a change citing you: **Confirm**, **Edit**, **Undo**
- an agent proposal or a scanned rule: **Accept**, **Edit**, **Reject**
- a rule already approved: **Edit**, **Retire**
- a proposal that lapsed after 7 days: **Accept anyway**
- a dropped row whose replacer still waits: **Confirm** or **Undo replacement**, which act on the replacer and put the old rule back in force

**Edit** opens a field of up to 400 characters. Save approves the row with the new wording; Cancel writes nothing.

The footer has **Accept all**, **Accept David's only**, **Open diff** and **Review later**. Accept all approves exactly the waiting rows the card shows, and a row that arrives after you opened the card is left for the next review. If a row in the batch was replaced or expired in the meantime, that batch is not applied and the card says `N rows changed. Review again.` (N is the batch size). **Accept David's only** approves just the rows citing you and leaves agent proposals. Both are off while an Edit field is open. **Review later** folds the card to its header and writes nothing. **Open diff** opens the comparison in a table, with the copies of each directive and what happens to them; see [Orchestrating](orchestrating.md). On an item page the card is one line, **Hand-off contents · N to review**, which opens that item's Directives section.
