# Developer tooling

## Release and install gates

`scripts/run_release_tests.sh [BASE_REF]` runs the release suites for the changes since `BASE_REF` (default `origin/main`), then the budget tests (engine `idle_spawn_budget`, UI PR-link index and retry budgets). On a pass from a clean tree it writes the stamp `target/perf-gate/<HEAD>.json`. The stamp records the base commit and the host OS. `scripts/perf-gate.py` checks stamps.

- **Landing on main.** `scripts/land-main.sh <candidate>` is the only way to move `main`; do not push to `main` by hand. It refuses unless all three checks pass:
  - the candidate is a fast-forward of `origin/main`;
  - its workspace version is greater than main's;
  - a passing release+budget stamp exists whose run diffed against a commit already in `main`. The stamp may be for the candidate itself, or for an ancestor when only docs, `CHANGELOG.md`, crate or script tests, or the version bump changed since.

  It copies stamps from the desktop build slots first (`perf-gate.py fetch desktop`), then pushes. `--dry-run` checks without pushing. `--skip-perf-gate "<reason>"` skips only the stamp check: it lands one extra commit that appends the reason to `docs/internal/perf-gate-overrides.md`. Procedure: [docs/internal/landing-main.md](../internal/landing-main.md).
- **Desktop (Linux) slots.** `scripts/remote-cargo.sh start` also runs `scripts/run_release_tests.sh` from the slot's checkout, for example `scripts/remote-cargo.sh start --admit --checkout <repo> <sha> <target> 0 <host> ~/Work/mast-wt-build-a a rc-<short sha> -- scripts/run_release_tests.sh <main sha>`. Pass main's commit id, not `origin/main`: the slot checkout's remote refs may be stale. The stamp stays in that slot worktree until `perf-gate.py fetch <host>` copies it.
- **Linux install.** `scripts/install-linux-app.sh [binary] [--commit <sha>] [--skip-perf-gate "<reason>"]` refuses a binary without a passing release+budget stamp for `--commit` (default HEAD). The real-data soak is macOS-only and not required here.
- **macOS install.** Run a real-data comparison against the installed binary:

  ```sh
  scripts/perf-soak.sh <candidate> --baseline <installed> --real
  ```

  The soak uses a read-only backup of local data in a sandbox and records its result. `scripts/install-macos-app.sh <candidate> <app-path> <bundle-id>` refuses to install without passing release and budget tests and a passing real-data baseline soak of that exact binary (`perf-gate.py check --binary <candidate>`). It also supports `--skip-perf-gate "<reason>"`, which records an override.

`perf-gate.py check` options:

- `--commit <sha>`: check that commit instead of HEAD.
- `--release-only`: skip the soak.
- `--main <ref>`: the coverage rule used by landing.

Tests: `scripts/tests/test-perf-gate.sh`, `scripts/tests/test-land-main.sh` and `scripts/tests/test-install-linux-app.sh` (bash and python, no cargo).

## Headless UI driver

`scripts/ui-drive` runs a test-only driver in a seeded scratch sandbox. `start` begins a warm session; `tree`, `click`, `type`, and `key` inspect and operate it; `stop` ends it. Locators include `#selector`, `role[name="Name"]`, and `text="..."`. `start --render` enables `png`. `scripts/ui-drive run <file.yaml>` runs a scenario in a separate sandbox; `--render` includes a PNG on failure and `--out <directory>` selects the output directory. See `crates/ui-driver/scenarios/` for examples. The driver builds test binaries and is not part of the installed app.

`scripts/ui-flow.sh <scenario.yaml> [<scenario.yaml> ...]` runs each scenario from the default workspace settings with the light theme. It writes one storyboard per flow and a `flow-manifest.json` with step timings, assertions, and checkout provenance under `$CARGO_TARGET_DIR/ui-flow/` (or `target/ui-flow/` when unset). Give each acceptance assertion a `criterion` and use `caption` to describe what the frame shows. The `world` block accepts only fixture data and a mock harness. Use `mod-` for Cmd on macOS and Ctrl on Linux in a key chord.

The driver uses `sandbox-exec` on macOS and requires `/usr/bin/bwrap` with user namespace support on Fedora. Linux rendering also needs the lavapipe Vulkan ICD from `mesa-vulkan-drivers`. The launcher clears the inherited environment and runs in scratch storage on both hosts.

## UI preview

`scripts/ui-preview.sh` renders offscreen previews. Use comma-separated selections with `--themes`, `--screens`, `--styles`, and `--layouts`, for example:

```sh
scripts/ui-preview.sh --screens chat,details --styles default --layouts minimal
```

`MAST_PREVIEW_WIDTH` changes the width. `MAST_PREVIEW_CODE_REF=1` and `MAST_SNAPSHOT_POPULATED_CHANGES=1` populate the code reference and Changes fixtures. `--serve <request-directory>` starts the persistent preview server. Previews run a Cargo test on macOS with a Metal device, or on Linux with the lavapipe Vulkan driver and no window system (see `docs/internal/ui-preview.md`); outputs are under `target/ui-preview/` unless `CARGO_TARGET_DIR` is set.

## Pruning a shared target directory

Cargo keeps every superseded build of a workspace crate. On macOS each debug build also leaves its object files in `deps/` for debug info, so a target shared across branches grows by gigabytes a day. `scripts/prune-cargo-target.py <target-dir>` keeps the newest three builds of each workspace target in `deps/` and `examples/`, counting check-only builds separately, and deletes older ones and the profile's incremental cache. A build counts as workspace code only when its dep-info lists a crate root inside the repository, so third-party dependencies stay in place even when one shares a workspace target's name. It refuses to run while a build holds the target's Cargo lock. Run it only after the target's user has finished, because Cargo releases the lock while tests run. `--dry-run` reports what it would remove; `--keep N` changes how many hashes stay. `python3 -I scripts/tests/prune_cargo_target.py` tests it.

## Remote Cargo builds

`scripts/remote-cargo.sh` runs a command detached on the Fedora desktop (`david@100.105.54.55`, slots `a` to `e` (`f`, `g`, `h` retired), all managed by the MacBook; they may run at the same time, each with its own target directory) or the laptop (`david@100.76.3.65`, slot `b`) and waits for it without matching process command lines.

- `start <host> <remote worktree> <slot> <name> -- cargo <args...>` runs the cargo command in the worktree (an absolute path on the host, or relative to its home) under `setsid nohup`, logs to `/tmp/<name>.log` and writes the exit code to `/tmp/<name>.exit` when it ends (with `.pid`, `.start` and `.claim` beside them). The slot's environment comes from `~/Work/mast-slot-<slot>.env` when that file exists (laptop; it is sourced by plain `sh`, so keep it POSIX), otherwise `CARGO_TARGET_DIR=~/Work/mast-target-<slot>` (desktop). It refuses a name already in use and a slot that holds a running job started through the script. Jobs started by hand are not seen, so check the slot first. Names are single-use, so use a new one for a rerun. The files live in the host's `/tmp` (tmpfs on both hosts, so logs use memory and a reboot makes the job `unknown`).
- `start --admit <host> ...` is the mode for concurrent slots: only the slots in `REMOTE_CARGO_SLOTS` (default `a b c d e`; `f`, `g` and `h` are retired and refused even when listed), each in `~/Work/mast-wt-build-<slot>` with `CARGO_TARGET_DIR` `~/Work/mast-target-<slot>`, and `CARGO_INCREMENTAL=0` except in slot a, with `CARGO_BUILD_JOBS`, `NEXTEST_TEST_THREADS` and `RUST_TEST_THREADS` defaulting to 6 when the slot env sets none; it refuses when six jobs already run (`REMOTE_CARGO_MAX_JOBS`), when free space on the filesystem of the slot's `CARGO_TARGET_DIR` (symlinks followed, so `/mnt/rust-builds` for slots linked there and `/home` for a plain directory) after reserving 10 GiB per running job whose target is on that same filesystem is under 15 GiB (warning under 50 GiB), or when `MemAvailable` less 1 GiB per running job (D-112; was 2 GiB) is under 4 GiB. `start --quiet-window <host> ...` needs an idle host and takes the device and quiet-window locks exclusively. `--admit` shares the device lock, so it excludes `--device-serial` jobs and windows; every start, with or without an option, holds the quiet-window lock shared, so no start runs during a window. The three options cannot be combined. `--owner <name>` (default `macbook`) records who a job is for in `/tmp/<name>.owner`: the MacBook manages every slot `a`-`e`, so only `--owner macbook` is accepted and any other owner, including `laptop`, is refused (no override flag). Policy, not enforced by the script (D-73): use slots `a b c` (targets on `/mnt/rust-builds`) by default; start on the overflow slots `d` or `e` (targets on `/home`) only when CPU and RAM pass the D-25 gate (memory ≤85% and CPU ≤190% of the 12 cores, both averaged over 5 s; check it with `scripts/desktop-gate.sh desktop`) but `/mnt/rust-builds` lacks disk; slot `f` is retired. Every start, in any slot, needs the D-25 gate (memory ≤85% and CPU ≤190% of the 12 cores, both averaged over 5 s; check it with `scripts/desktop-gate.sh desktop`) and a heavy one at least 50 GiB of projected free disk on its target's filesystem; incremental builds follow each slot env. For v0.3.0, use the Fedora desktop with a fresh coordinator GO for each invocation. MacBook Cargo runs require David's approval. Per-host limits come from `~/Work/mast-remote-cargo.conf` (`REMOTE_CARGO_MAX_JOBS`, `REMOTE_CARGO_JOB_RESERVE_KIB`, `REMOTE_CARGO_MIN_MEM_KIB`, `REMOTE_CARGO_JOB_MEM_KIB`, `REMOTE_CARGO_SLOTS`, `REMOTE_CARGO_DIR_<slot>`), read only for these two options. The locks do not bind older copies of the script or hand-run cargo.
- `start ... --checkout <repo> <sha> <target dir> <0|1> <host> <worktree> ...` also creates or moves `<worktree>` to `<sha>` of `<repo>` and writes the slot env file, all under the slot lock and only while the slot is idle, so no other start can move the checkout under a job. `<repo>` and `<target dir>` are relative to the host's `$HOME`. The build queue starts every job this way.
- `fence <host> <name>` settles a start whose answer was lost: it prints `fenced` when the job has not run and now never will (a start still on its way is refused), `started` when its runner claimed it, `exit N` for a process result, or `infrastructure <reason>` for a wrapper failure. The name stays used.
- `start --device-serial <serial> <host> ...` (the option comes right after `start`) makes the start take the host-wide device lock `/tmp/remote-cargo-device.lock` and check free space on `$HOME` with `df -Pk` before it claims a slot. The runner keeps the lock for the whole job, so one device runs one such job at a time: a second start waits up to 10 seconds (`REMOTE_CARGO_DEVICE_WAIT` changes that), then refuses and names the last holder. Free space below 15 GiB (15728640 KiB) refuses the start; below 50 GiB (52428800 KiB) the start goes ahead with a warning. The job's cargo drops the lock's descriptor, so a daemon it leaves running (sccache, for example) does not keep the device locked. Without the option a start takes no device lock and checks no space, as before. Only the cargo start path is covered: a `wait`, `status` or `stop` never takes the lock.
- `wait <host> <name> <minutes|Ns>` blocks until the exit marker appears and prints the result, up to 26 failure lines (`error` at line start, nextest `FAIL`, `FAILED`, `panicked`), the last few `test result` or nextest `Summary` lines, and a five-line tail. A bare number is minutes. Exit codes: 0 job succeeded, 1 job or wrapper failed, 2 unknown job, 124 timeout, 125 the job died without a marker, 255 ssh failed. A timeout leaves the job running; wait again.
- `status <host> <name>` prints `running`, `exit N`, `infrastructure <reason>`, `died` or `unknown`. It exits 1 for `died` or `unknown` and 0 otherwise.
- `stop <host> <name>` ends a running job: it sends TERM to the job's own process group, waits up to ten seconds for the exit marker (the job's exit is 143), then sends KILL and writes exit 137 itself. It exits 0 when the job stopped or had already finished, 1 when the job is not running or its pid is not the job's runner, and 2 for an unknown name. It never matches by command line; do not use `pkill -f` or `pgrep -f` on a build host, because a pattern such as `sleep 60` also matches someone else's process.
- Every liveness check compares the pid with the process start time recorded in `/tmp/<name>.start` (field 22 of `/proc/<pid>/stat` where there is a `/proc`, else the `ps` start time), so a pid the host reuses after a runner dies without a marker reads as `died` (exit 125 from `wait`) instead of a job that never finishes, and `stop` leaves that process alone.
- A start that cannot confirm its runner within five seconds claims the name as abandoned in `/tmp/<name>.claim`, so a runner that wakes up late exits without running. The name stays used; pick a new one.
- The command after `--` must be `cargo`, or `scripts/run_release_tests.sh` (exactly that relative path, run from the slot's checkout) for release-gate runs. An approval rule can only match the text of the call, so the script checks the program. That limits the text of the call, not what cargo itself runs (`cargo run`, build scripts and aliases still execute other code).
- Jobs run with `TMPDIR` set to `<CARGO_TARGET_DIR>/rc-tmp` (only when the target exists; a missing target is never created), so test fixtures land on the slot's build disk instead of the host's small `/tmp` (whose inodes a full run once used up). The directory is kept between jobs, because an sccache server a job starts keeps that `TMPDIR` after the job ends; entries older than a day are removed at the next start, and a `cargo clean` that empties the target gets it made again. When the slot's `RUSTC_WRAPPER` is sccache, the job first runs `sccache --start-server` with `TMPDIR=~/.cache/sccache-tmp`: the server outlives the job and serves every job on its port, so it must not inherit a job's `TMPDIR` (if one is already running, nothing changes).
- The receipt's `passed`, `failed`, `skipped` and `timed_out` counts come from the last nextest `Summary` line only (or the `test result:` lines of a plain `cargo test`), so a run that prints earlier summaries or repeats its failures is not counted twice.
- The script is POSIX `sh`. Started from bash 3.2 (the macOS `/bin/bash`), it re-runs itself under a bash 4+ from `REMOTE_CARGO_BASH`, `/opt/homebrew/bin/bash` or `/usr/local/bin/bash`, or stops with a message saying which to install.

From a worker chat, start the job with a plain `start` call (it returns at once) and run the wait through `run_command` (`scripts/remote-cargo.sh wait <host> <name> 40`) instead of blocking in the harness shell: Mast tracks the wait, the chat ends its turn, and the wake carries the trimmed result with a note for exit 124 (still running, wait again under a new key), 125 and 255. `run_command` works from Cursor chats too. See [docs/mcp.md](../mcp.md).

Each call is a single plain command, for example `scripts/remote-cargo.sh start david@100.105.54.55 /home/david/Work/mast-wt-x a my-test -- cargo nextest run -p mast-engine --test engine`.

How the desktop host is reached over Tailscale, how its ssh key and GitHub sync were set up, and what to check when it fails: [docs/internal/desktop-build-host.md](../internal/desktop-build-host.md).

The remote wrapper reports detected setup failures as `infrastructure <reason>`
via status, fence, wait and stop. An admitted start or quiet window refuses an
unreadable or failing slot environment with `infrastructure slot-env:`. Shell exits 126 and 127 are ambiguous across
wrapper launches and Cargo processes, so they are reported as infrastructure
and excluded from model outcomes, including for older numeric markers.

`sh scripts/tests/test-remote-cargo.sh` tests the script on one machine with a fake `ssh`, `df`, `flock`, `setsid` and `cargo` (the device-lock, `--admit` and `--quiet-window` tests use the real `flock` and lock paths of their own; `RC_SH=bash` or `RC_SH=dash` runs the remote script under that shell); it needs `perl`.

## Commit message hook

Mast commits carry no agent attribution. `.githooks/commit-msg` refuses a message with a `Co-Authored-By` or `Signed-off-by` naming a coding agent or bot, or a "Generated with" footer; turn it on in a clone with `git config core.hooksPath .githooks` (it never installs itself; note that a set `core.hooksPath` makes Mast's Rules mode ask before git commands, see [permissions](../guide/permissions.md)). `sh scripts/tests/test-commit-msg-hook.sh` tests it.

## Agent process lifetime

Every harness child (Claude, Codex, Cursor, opencode, ACP, the Antigravity sign-in) is spawned through `mast_harness::process::spawn`, which gives it a private process group. Dropping the handle (`GroupChild`) kills the whole group. If Mast itself is killed, Linux sends the child SIGKILL (`PR_SET_PDEATHSIG`) and a small `sh` watchdog joined to the group kills the rest; macOS has no PDEATHSIG, so the same watchdog polls once a second (it kills the group when its parent is no longer the Mast process that started it, and falls back to a plain liveness check if `ps` gives no answer).

- Linux ties PDEATHSIG to the spawning *thread*, so `process::spawn` forks and starts the watchdog on one process-lifetime thread (`mast-child-spawner`) whatever thread calls it. It must be called inside a tokio runtime and returns an error, never a silent inline spawn, if the spawner is unavailable.
- The watchdog stays in the group until Mast dies or the group is killed, so it also reserves the group id. The group kill on drop only fires while the leader is unreaped or the watchdog is still running; otherwise the id may have been recycled and the group is left alone.
- Orderly shutdown sends TERM to the whole group, which also ends the watchdog. Once the leader has exited, descendants such as MCP servers therefore get no grace period (the next signal is the final KILL), which is still better than orphaning them.
- Commands that are not spawned through `process::spawn` are unchanged: `login_command` for each CLI, and the short-lived probes that use `Command::output`.

Check it with `cargo nextest run -p mast-harness process::tests` (Linux or macOS): the tests SIGKILL a parent and assert the leader and grandchild are gone.

## Quota check

`python3 -B scripts/check-quotas.py` reads the running engine's `ListAgentAccounts` and `ListManagedAccounts` (over its loopback IPC WebSocket, port `MAST_IPC_PORT` or 27654, with a fresh usage probe unless `--cached`) and `agy --output-format json --print /usage`. It prints one JSON object with `usedPercent` and `remainingPercent` for each window of `antigravity`, `claude-code` and `codex`. It exits 1 when a harness has no window, and still prints the reasons in `errors` and `warnings`. A harness that has no windows now but had some in this script's last run, under 60 minutes ago with no window reset since, is a warning naming that reading's age, not an error; the script keeps its last ready windows in `$XDG_CACHE_HOME/mast/check-quotas-last.json` (default `~/.cache`). A Claude read within a minute of the last one, or during a back-off after the usage service answered 429, returns the last good reading (up to 30 minutes old), so a forced probe can be up to that stale; a warning then gives the reading's age. A Retry-After longer than 30 minutes is cut to 30. With `--cached` the engine reads nothing: each agent account shows its last fresh reading up to 30 minutes old, kept across engine restarts (for Claude also the quota broker's reads), or no windows when there is none; a managed account shows its last probe in this engine run. The script uses only the standard library and accepts loopback URLs only.
