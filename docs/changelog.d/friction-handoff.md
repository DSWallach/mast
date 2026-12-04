- Hand-offs (friction C42):
  - a hand-off whose successor was archived or deleted before it took the role can be retried. The same `idempotencyKey` reports the failed attempt again. A new key releases the old reservation, brings the workers back and starts a fresh attempt. An automatic hand-off whose successor died is replaced like a parked one;
  - handing off a chat that was already replaced returns its current successor and says whether it is live, instead of a conflict;
  - new tool `move_standing_role` (Manager, Lead, Coordinator) gives the role, its work item, workers and wakes to a chat that already exists. The target must be live, in the same Space, project and device, and hold no role. The move is recorded like a hand-off;
  - "Manager already started" now names the chat holding the role, says whether it is live, archived or on another device, and lists what to do: message it, hand off from it, or move the role.
- Automatic review dispatch on `report_to_parent` completion (friction C43):
  - a new commit of an item goes to the live reviewer of its previous commit, after that reviewer's current turn, which checks its earlier findings in its own chat. A fresh reviewer starts only when that one is archived;
  - the reviewer reports to the orchestrator that owns the item: the deepest live Lead or Coordinator over it, else the Manager. Reviewers no longer count against a Lead's Worker limits;
  - a chat started by hand as a Reviewer on the item cannot change its status or hand it back either.

  Already covered before this release: 19e805fbf made the landing verdict count only from the item's dispatched reviewer (verdict routing). The (item, commit) dispatch record already kept a second reviewer from starting for a commit under review, and a dispatched reviewer was already refused `set_status` on its item.
- Peer worktrees (friction C88): at the worktree limit, a peer prunes its merged or idle worktrees before refusing a branch. It skips worktrees that are dirty, used in the last hour, or in use by a running process, a live chat, or a build job that is waiting or running. If it cannot read the chats or the build queue, it prunes nothing. A refusal names the oldest worktrees and how to free them. `MAST_PEER_WORKTREE_LIMIT` (default 32) and `MAST_PEER_WORKTREE_IDLE_DAYS` (default 7) set the limit and the idle age.
