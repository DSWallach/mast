## Hand-off packet (current, rendered by Mast from records)
Role: Manager
Scope: Better Instruction management (item `proj-1`)
Predecessor: Manager (chat `chat-mgr-1`)
Trigger: automatic hand-off: context limit

### Active items
- [active] Better Instruction management (item `proj-1`). Owned by Manager (chat `chat-mgr-1`)
  - [active] S3 · Hand-off packet (item `s3`). Owned by T10 worker (chat `chat-w1`), branch `work/im-t10-handoff-packet`, worktree `/home/u/Work/mast-wt-t10`
  - [userActionRequired] S4 · Directive kinds (item `s4`)
    - [pending] Lapse rule (item `s4a`)

### Workers
- T10 worker (chat `chat-w1`): running, claudeCode claude-opus-5-5, context 84k (42%). Last report: STATUS: building on slot b
- T11 worker (chat `chat-w2`): idle, codex. No report yet

### Open Required Actions
- `ra-1` on S4 · Directive kinds (item `s4`): Pick the default override expiry (from chat `chat-w2`). Links: Spec: mast-artifact:7787a99e

### Queue
- build `job-9` [running] nextest handoff_packet, chat `chat-w1`, slot b
- orchestrator wake: 1 event(s) due at 2026-12-03 10:05 UTC (held: window)
- scheduled task Nightly bugs (`task-3`), next run 2026-12-04 02:00 UTC

### Pending reports
- T11 worker (chat `chat-w2`) workerReport at 2026-12-03 10:00 UTC: T11 done at abc1234; nextest 41 passed
These are still held and will arrive as wakes; do not act on them twice.

### Recent messages from David (history, verbatim; relays excluded)
- 2026-12-03 09:00 UTC:
  > Ship S3 before the UI overhaul lands.
- 2026-12-03 09:30 UTC:
  > Two lines
  > verbatim.
