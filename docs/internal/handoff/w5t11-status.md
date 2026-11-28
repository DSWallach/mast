# W5-T11 status (model performance statistics)

Update this file in every push to `work/v030-model-stats`. Plan:
[w5t11-model-stats-macbook.md](w5t11-model-stats-macbook.md).

- **Milestone:** (a) run-record schema and task capture. Local candidate ready for targeted verification.
- **Last synced v0.3.0 SHA:** `e6469146528639eb900b01bfb26b0ebcf0323def`, verified against origin and already an ancestor of the handoff.
- **remote-cargo.sh source:** Script extracted from the verified `origin/david/cargo-slots-e-f` commit `94ca40a612afa7ce90c0b8a2f4a1dbae353f0744` and run with Homebrew Bash. The branch is separate from the feature checkout.
- **Builds in use:** No active W5-T11 job. Slot e completed baseline verification. Slot f and MacBook local are unused by this work.
- **Tested SHA and evidence:** Baseline `be3d72cc16bd3f372d2c785f8ff151058ad2efda`, Fedora slot e job `w5t11-a-baseline-be3d72cc`, `cargo nextest run -p mast-engine --lib model_fit`, 50 passed.
- **Proto/RPC changes announced:** none
- **Hooks added to non-owned files:** Completion capture in `orchestrator_wakes.rs`, successor capture in `credit_fallback.rs`, `context_usage.rs`, `work_outline_launch.rs`, and `automatic_manager_handoff.rs`. The engine opens the ledger at assembly, and `token_usage/query.rs` supplies attempt totals.
- **Open questions for the user:**
  - Price table for `est_cost_micros`: which per-million-token prices to use per
    model, or leave cost empty and report tokens only?
  - Coordinate the verified gate capture with W3-T5b. The completion tool has a SHA and free-text evidence, so its run record is unscored.
- **Review feedback:** The persistence acceptance case covers opening a v1 profile with existing outcomes and floors, preserving those rows, refusing v3, and staying idempotent when the same attempt reports again after a restart. A completion report attests that the attempt was reported. A verified gate event supplies the evidence for the model-fit outcome.
- **READY TO MERGE:** none

## Log

- 2026-11-28: branch cut from origin/v0.3.0 at e64691465; hand-off doc written.
- 2026-11-28: MacBook SSH access to the Fedora desktop verified. The receiving worktree is bound at the handoff SHA. The source checkout on the Fedora laptop is clean at the same SHA.
