# Engine follow-ups (batch E)

- A command's exit now wakes the successor of a coordinator that handed off without a standing role (the hand-off record is followed), and the successor's prompt says so.
- The role-less coordinator memo is cleared only when its inputs change (outline, Chat or standing-role rows), not on every session write.
- Spec loop: files at the repository root count as no subsystem, a worktree git cannot read raises one Required Action at closeout, the worktree read is async-safe and takes no git locks, and a direct put never overwrites an unreadable orchestration row.
- Worker launches give their quota reservation back when the launch fails, and a launch the broker moved to another provider says so in the reply. The quota estimate file is written without holding its lock.
- Tests: launch wiring with a fake quota gate; an `EngineCore` drop releases the context-swap hook.
