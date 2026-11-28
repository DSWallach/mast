# W5-T11 status (model performance statistics)

Update this file in every push to `work/v030-model-stats`. Plan:
[w5t11-model-stats-macbook.md](w5t11-model-stats-macbook.md).

- **Milestone:** not started. Next: (a) run-record schema and task capture.
- **Last synced v0.3.0 SHA:** e64691465 (branch cut point)
- **remote-cargo.sh source:** not set (merged `origin/david/cargo-slots-e-f` at <sha>, or ran the script from a checkout of it, until it lands in v0.3.0)
- **Builds in use:** desktop slot e: none; desktop slot f: none (max 1 heavy job across e+f; never slots a–d); MacBook local: none (max 1 at a time, macOS-only tests included)
- **Tested SHA and evidence:** none yet (record where: slot e/f job name, or MacBook local)
- **Proto/RPC changes announced:** none
- **Hooks added to non-owned files:** none
- **Open questions for the user:**
  - Price table for `est_cost_micros`: which per-million-token prices to use per
    model, or leave cost empty and report tokens only?
  - Does the MacBook have ssh access to `desktop` over Tailscale yet?
- **Review feedback from the laptop/desktop side:** none
- **READY TO MERGE:** none

## Log

- 2026-11-28: branch cut from origin/v0.3.0 at e64691465; hand-off doc written.
