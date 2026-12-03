# W10-C Context profile panel writes — Failure Matrix

Closes verification row REQ-76. Durable state: the Space's `.mast/AGENTS.md` and `.mast/context.toml`, written by `save_space_files` in `crates/engine/src/rpc/context_profile.rs`, and read by the read/compile RPCs.

## 1. State inventory

| State | Storage | Lifecycle |
|---|---|---|
| `.mast/AGENTS.md`, `.mast/context.toml` | Files in the Space root (repository) | Written atomically (temp file in `.mast`, fsync, rename); the file is the only copy |
| Load-time content hash | Held by the UI editor and sent as `expectedHash` | Per editing session; checked on each save |
| Temp files `.mast-profile-<uuid>.tmp` | In `.mast` | Removed by `TempGuard` on any failure |

## 2. Failure matrix

Cases: **R** replay, **S** restart or crash mid-write, **X** bad or stale input, **C** concurrent edits.

| Case | Required behaviour | Test |
|---|---|---|
| **R** save the same text again | Content already matches the file, so the write is skipped and the reply is the current files. | `create_update_conflict_and_idempotent_retry` |
| **R** retry after a lost reply | Same as above; no hash mismatch because matching content wins first. | same test |
| **S** crash or error during write | Rename is the commit point. Before it the original file is whole; after it the new one is. The temp file is removed on error, and a leftover from a hard crash is ignored by readers. | `write_atomic` and `TempGuard` |
| **S** two files in one save | Both are validated before either is written, so a refused file blocks the pair. A crash between the two renames can leave one new and one old file; the next load shows exactly what is on disk and the hash check keeps edits honest. | `save_space_files` ordering |
| **X** file over the byte limit, or symlink or directory in the way | Refused with a message; nothing written. | `oversize_and_symlink_writes_are_rejected` |
| **X** file truncated or not UTF-8 on disk | Shown read-only; a save is refused, so a lossy preview is never written back. | `truncated_and_non_utf8_files_are_read_only` |
| **X** `.mast` is a file or symlink, or Space root missing | Refused; no directory is created through a symlink. | `save_space_files` checks |
| **X** nothing to save | `BadParams`. | `save_space_files` |
| **X** missing files | Read returns empty content with no hash and no error. | `read_missing_space_files_returns_empty_without_errors` |
| **C** file changed on disk since load | The hash differs from `expectedHash`, so the save fails with "changed on disk… Reload before saving" and nothing is overwritten. | `create_update_conflict_and_idempotent_retry` |
| **C** two editors saving | The first save wins; the second fails the hash check and reloads. | same test |
| **C** wrong device | Both methods follow `targetDeviceId`. | `both_methods_follow_target_device_id` |
