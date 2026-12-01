Preamble that is not a section.

# Space Rules
<!-- mast: roles=worker,verifier,reviewer,coordinator tiers=1,2,3 priority=high -->
Read the plan before editing. Keep commits small.

## Crate Map
<!-- mast: roles=worker,reviewer tiers=2,3 priority=low -->
- `crates/core`: shared types.
- `crates/app`: the binary.

## Git Habits
<!-- mast: roles=worker,coordinator tiers=1 priority=high variant=short -->
One branch per task; no force pushes.

## Git Habits
<!-- mast: roles=worker,coordinator tiers=2,3 priority=high variant=full -->
One branch per task. Rebase onto the base branch before review. Never force-push a shared branch. Write messages in the imperative mood and explain why, not what.

## Build Slots
<!-- mast: roles=worker tiers=1,2,3 priority=normal -->
Run builds on the shared builder, one job per slot.

## Storage Contracts
<!-- mast: roles=worker,reviewer tiers=1,2,3 priority=high paths=crates/core/**,crates/store/{db,sync}/** -->
Stored ids never change shape. Add fields; do not rename them.

## Review Rules
<!-- mast: roles=reviewer tiers=1,2,3 priority=high -->
Cite file and line. Pin the verdict to the exact commit.

## Code Fence Example
<!-- mast: roles=worker tiers=1,2,3 priority=normal -->
```
# Not A Heading
```
