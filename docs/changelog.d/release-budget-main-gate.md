- Releases: the release and budget tests are now a required check before main moves, not only at Mac install time. The new `scripts/land-main.sh <candidate>` fast-forwards `main` only when three checks pass:
  - the candidate is a fast-forward of `origin/main`;
  - its version is greater than main's;
  - a passing `scripts/run_release_tests.sh` stamp covers the candidate. The stamp's run must have diffed against a commit already in main, and only docs, `CHANGELOG.md`, crate or script tests, or the version bump may have changed since.

  `--skip-perf-gate "<reason>"` lands an extra commit that records the override in `docs/internal/perf-gate-overrides.md`.
- Desktop build slots can produce stamps:
  - `scripts/remote-cargo.sh start` also runs `scripts/run_release_tests.sh` (still nothing else that isn't `cargo`);
  - stamps record their base commit and host;
  - `scripts/perf-gate.py fetch <host>` copies stamps from the slot worktrees.

  A version-only bump after the run no longer makes a stamp stale. `run_release_tests.sh` now defaults to `origin/main` (was `origin/work-outline-implementation`).
- `scripts/install-linux-app.sh` now refuses a binary without a passing release+budget stamp. Use `--commit <sha>` for a binary built from another commit, or `--skip-perf-gate "<reason>"` to install anyway. The soak stays macOS-only.
