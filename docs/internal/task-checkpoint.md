# Task checkpoints and credit fallback order

Code: `crates/engine/src/task_checkpoint.rs`, `crates/engine/src/credit_fallback.rs`.

## Task checkpoint

One commit under `refs/mast/wip/<itemId>`, parented on the worker's HEAD. The tree is the
working tree as `git add -A` sees it, built in a copy of the index, so the worker's HEAD,
index and files do not change. Metadata (item, base SHA, branch, chat, account, harness,
model, reason, creation time, note of at most 500 characters) is one JSON line in the commit
message. Repository hooks do not run.

- An item id that is not a plain ref component is cleaned and suffixed with a hash.
- One ref per item; the newest checkpoint wins. Same tree on the same HEAD writes nothing.
  The same tree on a new HEAD writes again, so restore never drops the worker's commits.
- A replaced or pruned commit is unreachable and git may collect it later.
- `restore(repo, item, dest, branch)` adds a worktree on a new branch: HEAD is the base
  commit, files equal the checkpoint, saved changes are staged.
- `list` and `prune` cover `refs/mast/wip/` refs that carry the metadata. Nothing prunes
  automatically yet.
- Not saved: ignored untracked files, an index-only version of a file that was edited again
  after staging, the files inside a submodule or nested repository, and a merge or rebase in
  progress (conflicted files keep their markers; `MERGE_HEAD` and rebase state are lost).
- A save that writes nothing keeps the earlier record, so chat, account, model, reason, note
  and time describe the stall that first saved this state, not necessarily the latest one.
- Limits (`Limits::default`): 60 s for the whole save, after which git and its helpers are
  killed; at most 5,000 untracked files and 256 MiB of them. Hitting one saves no ref.
- `restore` needs an absolute folder and resets to the commit's real parent.
- Untracked files that are not ignored are saved, whatever they hold. The ref is local.

## Fallback order

1. Another login of the same harness (Claude Code, Codex) with headroom above zero for
   the model that hit the limit: a signed-in managed account, or the Default login when its
   headroom is known. The successor chat is pinned to it before launch.
2. Per-model Claude limits only: one model down in place, unless the account's headroom for
   that model is known to be zero or less.
3. Another harness: the highest known headroom (its Default login or a managed account),
   else the first with unknown headroom in the old order (Claude first). A harness whose
   Default login is known to be exhausted, with no account that has headroom, is skipped.

A lineage never returns to an account of the current harness it already ran on, nor to
another harness it already used. Before a successor starts, the stalled chat's worktree
(the worktree the agent bound last that still exists, else its execution root; the Changes
pane's selection is ignored) is checkpointed once, and the commit and checkout path are
named in the successor's prompt. Re-binding an earlier worktree does not make it the latest.
A failed or over-limit checkpoint is recorded as `none` and does not block the successor. A
repository rooted at the home folder is never checkpointed. Manager fallback chains are
unchanged.

## Swaps and the hard-cap drain

`credit_fallback::CreditFallback::request_swap` moves a worker without an error: the `swap_worker` tool (Manager or Lead) and the hard-cap drain (`worker_swap.rs`) both call it. It reuses `apply_successor` (pin the account, checkpoint once, `create_swap_successor`, settle the old chat) under the record entry `swap`, so a chat has one swap: the first `requested:<kind>:<harness>:<account>:<model>:<reason hex>` key wins and a later request, manual or drain, replays the same successor. `swap_blocker` refuses archived, remote, parentless, standing-role and already-continued chats and a pending automatic hand-off. A swap whose turn is still running is kept in `PENDING_SWAPS`; the `worker_swap` loop finishes it when the turn ends (`now` interrupts instead).

The drain watches `last_completed_turn` on the session list. At a boundary it asks the quota source (`DrainQuota`, implemented by `quota_probes::QuotaView`) for the harness's used share and hard cap and calls `proactive_drain`. When it says to swap, `drain_plan` runs the usual `plan()` with code `usage_limit` (same lineage rules: never back to a harness the chain used) and only a `Switch` or `Successor` is carried out; `Report` means no provider has room and nothing happens.

## Wiring a quota source

`lib.rs` passes `quota_probes::QuotaView` to `credit_fallback::start_with_headroom` and the drain. It only peeks at the broker the launch and status paths build (no broker yet, or no reading for a provider, is unknown), and reads in-memory state only. `headroom(account, model)` is the hard cap minus the used share (reservations included) for a harness's Default login; the broker reads one login per provider, so a managed account is unknown and step 1 (another account of the same harness) is never taken from quota yet. `accounts(harness)` is still empty for the same reason.

## Not done here

- The `reusable_chat` account/model pin fix.
- Hydrating checkpoints into `AutomaticHandoff`.
- A successor on another harness starts on that harness's default model (a same-harness successor
  keeps the chat's model and options; a swap may name a model). Step 3 of the fallback order judges
  headroom on the harness default model, which may differ from the model the launch uses, and judges
  "unknown" on the Default login, while a successor chosen that way is not pinned and runs on the
  project's default account.
- Per-account quota: the broker reads one login per provider, so the drain and fallback step 1 cannot
  pick between managed accounts of one harness by quota.
