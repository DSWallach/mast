# Landing a release on main

Every merge to `main` is a release with a version bump (0.3.x+1). Releases land by hand, because the merge queue has no caller. The release and budget tests are a required check: `scripts/land-main.sh` is the only path that moves `main`. Never push to `main` directly. This applies to Managers and coordinators too: land every release with `scripts/land-main.sh`, not `git push origin <sha>:main`.

## Procedure

1. On the feature branch, merge the current `origin/main` if it moved. Resolve conflicts and push the branch (D-53).
2. Fold the branch's `docs/changelog.d/*.md` fragment into `CHANGELOG.md` under a new `## [0.3.N]` heading, and bump `[workspace.package] version` in the root `Cargo.toml` (and the workspace entries in `Cargo.lock`). You may do this before or after step 3, as plain commits or as a merge commit on top of the tested head: the stamp stays valid across commits that change only docs, `CHANGELOG.md`, crate or script tests, or the version lines.
3. Run the release tests on a desktop slot. Release-candidate runs for main get the next free slot (D-114), and the D-73/D-112 admission gate applies:

   ```sh
   main=$(git rev-parse origin/main)
   scripts/remote-cargo.sh start --admit --checkout <repo> <candidate sha> <target dir> 0 \
     <host> ~/Work/mast-wt-build-a a rc-<short sha> -- scripts/run_release_tests.sh "$main"
   scripts/remote-cargo.sh wait <host> rc-<short sha> 90    # through run_command from a chat
   ```

   The base must be a commit already in `main`, so the run covers everything the branch adds. `RESULT: pass` writes the stamp in the slot worktree's `target/perf-gate/`.
4. After a CLEAR review, check without pushing:

   ```sh
   scripts/land-main.sh <candidate> --dry-run
   ```

   It fetches `origin/main` and copies the desktop stamps (`ssh -o BatchMode=yes desktop`). It then checks that the candidate is a fast-forward, that the version went up, and that a release+budget stamp covers the candidate.
5. Land: `scripts/land-main.sh <candidate>`. If `main` moved after the check, the push is refused; go back to step 1.

## When the gate refuses

- Each refusal names what is missing:
  - no stamp;
  - a run whose base is not in main;
  - an earlier stamp made stale by code changes;
  - no version bump;
  - a candidate that is not a fast-forward.

  Fix the cause and re-run.
- Use `--skip-perf-gate "<reason>"` only with David's OK, and put that OK in the reason. The script lands one extra commit on top of the candidate. That commit appends `- <time> <candidate> land-main: <reason>` to [perf-gate-overrides.md](perf-gate-overrides.md), so every override is recorded in `main`'s history.

## Not covered

- The real-data soak is part of the macOS install gate only (`scripts/install-macos-app.sh`), not of landing.
- The gate runs on the client side. Nothing on GitHub stops a direct push to `main`.
