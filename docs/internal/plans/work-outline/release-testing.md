# Release testing

Replaces the Tests notes under "How we work" in `HANDOFF.md` for non-UI crates
(the coordinator folds this in). Written 2026-11-03 on branch `faster-releases`.

Landing on main requires a passing run: see [landing-main.md](../../landing-main.md).

## Quick start

```
cargo install cargo-nextest --locked          # once, user-level
scripts/run_release_tests.sh --build          # affected suites + installed build in parallel
scripts/run_release_tests.sh --all --build    # everything
scripts/run_release_tests.sh --dry-run        # show the selection only
scripts/run_release_tests.sh --quarantine     # also run the quarantined tests (not fatal)
```

The base ref defaults to `origin/main`; pass another as the
positional argument. The script maps changed paths (committed since the base, plus
uncommitted and untracked) to crates, widens to every crate that depends on them
(`cargo metadata`), and runs only those. A change to `Cargo.toml`, `Cargo.lock`,
`rust-toolchain.toml` or `.config/` selects everything; a change to docs or scripts
selects nothing. `--build` builds `-p mast --profile installed` into
`target/release-build` (its own target directory, so it never contends with the test
build); the binary is `target/release-build/installed/zeron`. Install from there.

## Runners

- **Non-UI crates (engine, mcp, harness, proto, ...): cargo-nextest**, config in
  `.config/nextest.toml`. Each test is its own process, test binaries run in parallel
  (8 threads), and a test running 3 minutes (`slow-timeout` 60 s x 3) is terminated and
  reported as TIMEOUT instead of hanging the run.
- **mast-ui stays on `cargo test -p mast-ui --lib -- --test-threads=1`.** gpui tests
  rely on a single thread inside one process (shared platform/global state). nextest
  would give every test its own process, and a `max-threads = 1` group would still pay
  per-test process start-up for several thousand tests with no benefit. Use
  `perl -e 'alarm N; exec @ARGV' ...` for a time limit.

## Profiles

| Profile | Use | Behaviour |
| --- | --- | --- |
| `default` | local development | everything runs |
| `release` | release gate | quarantined tests excluded; failures retried twice, flaky passes reported; a failure on every attempt is new |
| `quarantine` | tracking the known-bad set | only quarantined tests, 2 threads; failures expected |

`cargo nextest run --profile release -p mast-engine` (add `-p` per crate, or
`--workspace --exclude mast-ui --exclude mast`).

### Engine integration tests

The engine's integration files are modules in one `engine` test binary, registered
in `crates/engine/tests/it/main.rs`. Register each new integration file there;
`scripts/check_test_isolation.py` (any Python 3) checks for omitted files. The shared home-isolation
initializer runs once per binary. nextest still launches a separate process for each
test, preserving isolation for tests that change environment variables.

**Full-suite baseline command: `cargo nextest run -p mast-doc -p mast-engine -p mast-mcp --no-fail-fast`.**
Do not use plain `cargo test` for the whole engine binary: its tests share one process, and tests that set
`PATH`, `HOME`, `SHELL` or `MAST_DISABLE_WORK_OUTLINE_WRITES` make hundreds of others fail (329 failures
against 5 under nextest at v0.3.0; see `docs/internal/testing/baseline-2026-11-28.md`). Those tests now fail
fast with that message under plain `cargo test`; `MAST_ALLOW_SHARED_PROCESS_ENV_TESTS=1` runs one alone.
`provenance_budget` asserts exact git-spawn counts, so nextest runs it exclusively.

Run a module with `cargo nextest run -p mast-engine -E 'test(/^agent_tools::/)'`.
For libtest, use `cargo test -p mast-engine --test engine agent_tools:: -- --test-threads=1`.
The single thread matters because some integration tests change process-wide state.
Self-executing tests must pass the full module-qualified test name to `--exact`.

On macOS, nextest's setup script selects the engine's periodic-repair fallback for
tests that do not exercise native file watching. Native watcher and file-search tests,
and the diff-publication, git-status stream and remote file-watch regressions, retain FSEvents. This avoids contention
in the macOS watcher daemon without changing application defaults or ordinary
`cargo test` runs. The test-only switch `MAST_TEST_DISABLE_NATIVE_WATCHERS=1` takes
effect only in a process with the home-isolation marker. To exercise every test with
native watchers, use libtest with one test thread. Setup scripts require nextest
0.9.98 or newer and are enabled by the repository configuration.

### Quarantine

The list is the "Known test failures" section of `HANDOFF.md`, written as `test(~name)`
filters in `profile.release.default-filter` (exclude) and
`profile.quarantine.default-filter` (include). They are duplicated because nextest has no
named filter sets; edit both. When a quarantined test is fixed, delete it from both.
When a new test fails in the `release` profile, it is a regression (or a new flake:
re-run it alone with `cargo nextest run -p <crate> <name>`; if it passes alone under
load only, add it to the quarantine and to HANDOFF).

### Flaky tests: retried in place, never hidden

One load flake used to throw away a whole ~25 minute gate run. Now the release gate retries in place:

- **nextest** (`retries = 2` in `profile.release`, no delay or backoff): a failed test runs up to twice
  more. Each attempt keeps its own `slow-timeout`, so a real hang still fails, after at most 9 minutes
  (3 attempts x 3 minutes) for most tests and 15 minutes (3 x 5 minutes) for the `diff_sync_` engine
  tests, whose override allows 5 minutes per attempt. The gate's JUnit report marks a test that passed on a retry
  with `<flakyFailure>`. It is written to a path private to the run (a temporary
  `--tool-config-file` sets `profile.release.junit.path`), so another nextest run in the same checkout
  cannot replace it. A missing report after the test step fails the run: without it the gate cannot
  say which tests were flaky.
- **libtest suites** (`mast`, `mast-ui`, UI preview provenance) cannot retry one test inside a
  `cargo test` run. `scripts/release_flaky.py libtest` runs the suite as before; when it fails, it reruns
  each failed test alone (`-- --exact NAME --test-threads=1`, a fresh process) up to twice more. A
  rerun counts as a pass only when it prints `test NAME ... ok`. The `mast` suite runs with
  `--no-fail-fast`, so a failure in the `mast` binary cannot skip `first_run`. Retries happen only when
  every test binary Cargo launched (`Running ...`) printed its banner and summary and the named failures account for every failed count;
  a crash, a binary killed mid-run or a build error is not retried. The suite time limit (`--timeout`)
  is one deadline for the run and all its retries, enforced by the helper: on expiry it kills the whole
  process group (descendants holding the output pipe included) and the step fails with exit 124. A
  timeout, a run killed by a signal, or a test binary Cargo reports as crashed (`(signal: N, ...)`)
  ends the step as a failure on any attempt, the first run or a retry. A failed retry earns another attempt only when its
  output is a complete libtest report of that one test failing; anything else (a harness that exits
  early, a filter that ran nothing) ends the step. Runs get `CARGO_TERM_COLOR=never`, and any ANSI
  colour left in the output is stripped before parsing. Each flaky pass is recorded as soon
  as it happens, so a later terminal attempt cannot drop it from the `FLAKY:` section. A test that fails only after other tests ran in the same process shows up
  as flaky, which is what it is.
- **Budget tests are never retried**: a budget that passes only on retry is a failure. The release
  profile sets `retries = 0` for `test(/budget/)`, the budget step runs with `--retries 0`, libtest
  never reruns a failed budget test, and a budget test that nextest still reports as flaky fails the run.

Every flaky pass is listed in the run's `FLAKY:` section and recorded in the perf-gate stamp
(`flaky_tests`, `flaky_count`); `perf-gate.py check` (and so `land-main.sh`) prints them. A test that
fails every attempt fails the run. More than 3 flaky tests in one run (`--max-flaky N` to change) also
fails it: one or two are the known load flakes, but more points at an overloaded host or a systemic
break, and a pass would hide it. File every flaky test (report_friction) so it gets fixed or quarantined.

### Terminal-heavy tests

`managed_accounts`, `m5_repos_diffs_terminals` and `pr_ticket_cache_login_shell` open
PTYs and login shells. At 8 concurrent tests, every `m5_repos_diffs_terminals` test hit
the 3 minute limit and three `managed_accounts` tests failed. They are in the
`terminal-heavy` test group (max 2 at a time); with that, both binaries pass (38 tests,
69 s).

## Measurements (2026-11-03, mast-engine, 1072 tests, 18-core Mac with other chats building)

| Runner | Result |
| --- | --- |
| `cargo test -p mast-engine --no-fail-fast` (today) | stopped after about 110 min with 37 of 79 test binaries done; extrapolates to 3.5 h or more |
| `cargo nextest run --profile release -p mast-engine` | 1072 run, 1072 passed, 56 quarantined skipped, **1184 s (about 20 min)** |

The first nextest run (before the `terminal-heavy` group) finished 956 tests with 11
failures/timeouts in `managed_accounts` and `m5_repos_diffs_terminals`; with the group
they pass. Timings include contention from other chats' builds, so treat them as an upper
bound.

**The Mac sleeps during long runs.** Maintenance sleep (about 16 min) pauses test
processes and nextest's timers, so a run looks hung and its wall clock is inflated (one
nextest run showed 6439 s wall for 1184 s of test time). Wrap long runs in
`caffeinate -i` (idle-sleep only, ends with the command), e.g.
`caffeinate -i scripts/run_release_tests.sh --build`.

## Process rules

- Only kill processes inside your own worktree. Never `pkill -f target/debug/deps`.
- Do not run long runs under `nice` (it cannot be raised again without root).
- At most two children run full suites at once.
- Seed a worktree cache with `cp -c -R` and wait for it to finish before running cargo.
  A cargo build started while the copy is still running leaves mixed artifacts and fails
  with "found crates with colliding StableCrateId values"; `rm -rf target/debug` and
  re-seed. A long-running command can be detached with `nohup ... &` plus `disown`
  (macOS has no `setsid`); background tool commands may be stopped after about 20 minutes.

## sccache: not adopted

- `installed` sets `incremental = true`, and sccache cannot cache incremental
  compilations. The workspace crates (the ones that change) would never hit; only
  third-party dependencies would.
- Third-party dependencies are already shared: seeding a worktree with APFS clones of
  `target/debug/{deps,build,.fingerprint}` costs seconds of disk time and no disk
  space, and registry crates are not rebuilt. The remaining cost is workspace-crate
  compilation, which sccache does not address.
- Workspace paths differ per worktree, so keys for path dependencies and anything that
  embeds absolute paths would also miss unless `--remap-path-prefix` is configured
  everywhere, which changes the backtraces in the installed binary.
- Adding a compiler wrapper to every build is a risk to the release path for no
  measured gain. Revisit only if clean builds of new dependency versions become a
  recurring cost.
