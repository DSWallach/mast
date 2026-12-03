# Mast Space
<!-- mast: roles=worker,verifier,reviewer,coordinator,lead,manager priority=high -->
Mast is a Rust and GPUI desktop app for coding agents. Stay within owned paths and preserve parentless chat behavior on autonomous-only changes.

## Git and worktrees
<!-- mast: roles=worker,verifier,coordinator,lead priority=high -->
Branch from the assigned base. Call `bind_chat_worktree` with the absolute root after creating or resuming a worktree. Keep commits scoped and free of agent attribution.

## Desktop Cargo
<!-- mast: roles=worker,verifier,coordinator,lead priority=high -->
Run Cargo on desktop slots assigned by the Work Outline. Use `scripts/remote-cargo.sh start --admit` for manual runs. Check `df -h .` first, aim for 50 GiB free, and hold new Cargo work below 15 GiB. Each slot owns its worktree and target directory.

## Engine RPC verification
<!-- mast: roles=worker,verifier,reviewer priority=high paths=crates/engine/src/rpc.rs,crates/engine/src/rpc/** -->
Changes to `EngineRpc::handle` require `cargo nextest run --workspace` to exercise its stack guard.

## Durable state and wire contracts
<!-- mast: roles=worker,verifier,reviewer priority=high paths=crates/proto/**,crates/doc/**,crates/sync/**,crates/engine/src/** -->
For persistence, sync, queues, and wire changes, cover applicable retries, restarts, stale state, and concurrent edits through the real entry point. Keep wire changes additive and default new fields for older peers.

## UI verification
<!-- mast: roles=worker,verifier,reviewer priority=high paths=crates/ui/**,crates/ui-driver/**,scripts/ui-preview.sh,scripts/ui-flow.sh -->
See `.claude/skills/mast-ui-render/SKILL.md`. Drive interactive changes through `scripts/ui-flow.sh` and publish a light-theme storyboard. For styling, publish a light-only preview. Hold a desktop slot for UI flows over SSH.

## Worker reports
<!-- mast: roles=worker,verifier priority=high -->
Use `report_friction` for tool failures and recurring workflow issues. Report the branch, exact SHA, test evidence, and next step with `report_to_parent`.

## Review
<!-- mast: roles=reviewer priority=high -->
Review the exact candidate against its assigned base. Cite file and line, triggering scenario, and expected behavior. Record the verdict with both SHAs. Leave commits and item status to the owning chat.

## Coordination
<!-- mast: roles=coordinator,lead,manager priority=high -->
Use one worker chat per item. Follow active dispatch and quota rules. Update state docs before `hand_off_orchestrator` and leave running jobs in place.

## Repository map
<!-- mast: roles=worker,verifier,reviewer tiers=2,3 priority=low -->
`crates/proto` owns wire types, `crates/engine` owns RPC and state, `crates/harness` owns provider adapters, and `crates/mcp` owns tool catalogs. Start with `ARCHITECTURE.md` and the relevant crate.
