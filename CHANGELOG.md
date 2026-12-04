# Changelog

## [0.3.12]

- Engine memory (bug daf1a2fd). The wake evaluator no longer opens a coordinator's transcript just to check its queue. It keeps one cached bit per closed transcript, checked against the saved snapshot's row stamp, and decodes the snapshot only when that changes, outside the wake lock and off the async executor. It still opens the doc when the queue holds something. Before, every coordinator it looked at stayed open; on a copy of a real profile that held over 130 MB after startup and kept growing. A queue check during an eviction reads the closing doc rather than the older snapshot.
- Engine memory: open transcripts are swept against the warm-doc limits every 30 seconds. Before, eviction ran only when another doc opened, so docs opened in a burst stayed resident.
- Linux: the engine limits glibc to 2 malloc arenas (unless `MALLOC_ARENA_MAX` or `glibc.malloc.arena_max` in `GLIBC_TUNABLES` is set) and returns freed heap pages to the OS once a minute. Per-thread arenas kept freed memory resident, which is how the laptop engine reached 2.3 GiB.

## [0.3.11]

- Role defaults (D-107): a worker a Lead starts with no model, effort or window now takes the project's worker-role model, effort and window, as a Manager's workers already did. That includes a project default on another harness. Naming only a context window no longer pins the launch to the local default model (Opus): the window is kept and the model comes from the role default. A worker or reviewer launch that arrives without the work-outline snapshot, such as an automatic hand-off whose model was empty, starts on the role default or the built-in worker model, never on the harness default. A Lead the Manager starts takes the Lead default, and a verifier the Manager or a Lead starts takes the Verifier default, never the Worker or Reviewer one. A model, effort or window the caller names still wins.
- Role defaults: a stored "Auto" model, effort or window no longer stops the lookup. Until a router chooses, Auto acts like Inherit, so a launch under an Auto project or item takes the next level up, down to the Space default. The settings panel shows that inherited value instead of "Auto (router picks)".
- Model defaults panel: the Space's Worker window shows "Built-in" when nobody set one. Before, the built-in 200K size the Space row always carries was labelled "Space", so a Space with no Worker defaults looked configured. A saved Space Worker model, effort and window still read as "Space", including a window saved at the built-in 200K size, and reach every Manager- and Lead-started worker.
- `scripts/desktop-gate.sh` now averages memory over the window as well as CPU: it reads `/proc/meminfo` at the start and the end of the window and uses the mean. Before, it read memory once, after the window. A window of 0 seconds is refused, and the `[seconds]` argument takes precedence over `DESKTOP_GATE_SECS`.
- Desktop build gate loosened so more jobs fit (D-112); the desktop's large, fast swap absorbs overshoot. `scripts/desktop-gate.sh` now admits a start while memory is at most 85% used (was 75%); CPU stays at most 190% of the 12 cores, averaged over 5 s. `remote-cargo.sh --admit` holds back 1 GiB of `MemAvailable` per running job (was 2 GiB) against the unchanged 4 GiB floor, so four running jobs reserve 4 GiB instead of 8 GiB. Each default is now one named constant: `MEM_PCT` and `CPU_PCT` in the gate, and `JOB_MEM_KIB_DEFAULT` (with `MAX_JOBS_DEFAULT`, `JOB_RESERVE_KIB_DEFAULT` and `MIN_MEM_KIB_DEFAULT`) in `remote-cargo.sh`.

## [0.3.10]

- `scripts/desktop-gate.sh` averages CPU over 5 seconds instead of 30 (D-110). The window is one variable, `DESKTOP_GATE_SECS` (default 5); the thresholds are unchanged: memory at most 75%, CPU at most 190% of the 12 cores.

## [0.3.9]

- Desktop auto-prune: a slot whose build output changed recently is skipped only within a quiet window that shrinks as the volume fills. The window is 30 minutes with at least 50 GiB free, 10 minutes below 50 GiB, and 2 minutes below 25 GiB, where only the hard checks still apply: slot locks, running jobs, processes in the slot, and Cargo's own locks. Free space is measured again before each delete. Before this, back-to-back jobs kept every slot "recent", and `/mnt/rust-builds` ran down to 11 GiB. Each pass now ends with one line that lists every skipped slot and why.

## [0.3.8]

- Desktop builds: the slot policy is D-73 as amended by D-75. Slots `a`, `b` and `c` are the default, with targets on `/mnt/rust-builds`. The overflow slots `d` and `e` keep their targets on `/home` and take builds when the live gate passes and either `a`, `b` and `c` are all busy or `/mnt/rust-builds` is short on disk. Slot `f` is retired, and `remote-cargo.sh` refuses it like `g` and `h`.
- `remote-cargo.sh --admit` measures the disk floor on the filesystem the slot's target really lives on.
- The automatic desktop prune also cleans the `d` and `e` targets on `/home`, with its own thresholds. It still runs when `/mnt/rust-builds` is not mounted.
- New `scripts/desktop-gate.sh` runs the D-25 live gate. CPU is measured in percent of the physical cores: busy means above 190% of the 12 cores, which is 95% of the 24 threads. I/O wait counts as idle. The memory limit stays at 75%. Only exit 0 permits a start.

## [0.3.7]

- Build: `cargo clippy --workspace --all-targets -- -D warnings` passes again on stable Rust 1.100 without pinning the toolchain. The lints are fixed mechanically, with no behaviour change. Where a fix would reshape a wire type or its callers, or behave differently on macOS, the lint is allowed on that one item with a one-line reason.

## [0.3.6]

- Manager hand-off: an automatic hand-off whose successor starts late now still moves the Manager role. It commits when the original chat's turn ends, or after 30 s, and the original chat's queued messages go to the successor. Moving the role and archiving the original chat happen in one step, so one item can no longer have two live Managers.
- Manager hand-off: a manual hand-off cancels a parked automatic one instead of being refused. A parked hand-off resumes after the successor's parent has itself handed off. If it still can't finish, it is cancelled with a notice naming the chat that holds the role: the reservation is released, the unused successor archived, and Workers go back to the original chat.

## [0.3.5]

- Quota: when Claude's usage endpoint is rate-limited, a reading up to an hour old still admits launches if it fits under the hard cap with a staleness margin (10% of a 5-hour window per hour of age, scaled to the window). It no longer holds every launch once it is 10 minutes old. Launches taken since that reading stay counted until a new reading arrives, and the reroute note gives the reading's age and the margin.
- Quota: Claude's Fable weekly limit is read from the usage endpoint as a "Fable Week" window. It caps Fable launches only and is shown with the other windows.
- Quota: "in flight" in quota status is now the share of the limiting window, to four decimal places. Twenty Claude launches at 2% show as 5.5% of a week, not 40%.
- Quota: each admitted turn reserves its expected cost by kind (worker, lead, manager, reviewer, your own message, steer, title) and model, instead of a flat 2%. A Fable turn reserves several times a Sonnet turn, and the cost is counted against each window from that window's real capacity, including the Fable weekly window. A steer into a running turn is now reserved too. The numbers are in `docs/design/quota-turn-costs.md`.
- Quota: a message you send over the cap ("sent anyway") is no longer dropped when the chat's running turn ends just as it is delivered. It now starts a new turn.
- Quota: "Earliest room" in a held launch's note no longer shows a time in the past. While a rate-limited reading is aged it counts the staleness margin, and launches kept past their reservation time count until the next poll.
- Quota: a fresh reading from one login ends the extra reservation hold that an aged reading from another login on the same account kept.
- Quota: a Claude model-scoped weekly limit named with a version ("Opus 4") or only by id ("claude-fable-5-1") is read as its family ("Opus Week", "Fable Week"), so it caps every version of that family.
- Quota: a steer is reserved on the account its running turn was admitted on, not on the chat's pinned or default login.
- Quota: a message sent anyway over the cap, whose send stopped before delivery (the running turn would not stop, or queued messages were being recovered), keeps its claim, so the retry goes out instead of being dropped as a replay.

## [0.3.4]

- Dev tooling: `scripts/desktop-auto-prune.py` and a systemd --user timer (`scripts/systemd/`) free the desktop build volume every 10 minutes. Below 100G free on /mnt/rust-builds it deletes build output (debug/, incremental/ caches, stale profiles) from the biggest idle slot targets until 200G is free, one directory at a time. It skips a slot whose remote-cargo lock is held, whose recorded job still runs, that a process uses (cwd or CARGO_TARGET_DIR, sccache excepted), whose Cargo lock is held, or whose output changed in the last 30 minutes. Runs are logged to /mnt/rust-builds/desktop-auto-prune.log; `--dry-run` only reports.

## [0.3.3]

- Feature: a project's Manager or an admin chat can start, resume, stop and read the spec loop (stages S0-S7) with the new `spec_loop` tool. The loop never starts on its own, a stop finishes the stage in flight and saves a `halted` flag, and a start resumes from the saved stage. Closeout-side effects (lead merge, integrate, worktrees, archive, hand-off) are not wired to the engine yet and block the loop with a reason. See `docs/internal/spec-loop.md`.
- Spec loop: stages S4, S5 and S7 now run in the engine. S4 waits until every Lead integration branch, armed or disarmed, of the project is on `main`; S5 reads the integrated commit from the project's merge-queue landings; closeout archives the project's finished worker chats and removes only their clean, landed worktrees (the worktree a chat bound, else its working directory) that no live chat still uses, reporting any it could not remove; closeout never archives a chat with a queued or dispatching turn, and cancels an archived chat's queued builds; Required Actions and the Ready to merge hand-off keep one open request per key, and a fresh one is raised after the user resolves it. A pending spec audit is no longer blocked because its auditor signed out, and a failed auditor launch that made no chat can be replaced by another independent auditor.
- Spec loop: the spec audit (S6) now runs in the engine. Auditors are dispatched like reviews, from a model family that implemented none of the project's landings, and their verdicts are read from each auditor's latest report. The audit request is filled from the project's merge-queue landings: the Manager chat, the implementer, the merge-gate review of every landing and the diff range. A Lead lane promoted to `main` by a rebase or cherry-pick, or deleted before its last landing reached `main`, now raises a Required Action that names the `git branch` command to fix it, where before the loop waited with no request. Closeout keeps a chat whose item has an open request, as the archive sweep does. Kept chat reports: the newest report wins when two saves arrive out of order, a retried final hand-back no longer overwrites a newer report, and the reports of deleted chats, and of archived chats after 30 days, are removed.
- Spec loop: a running loop now waits out a pending spec audit by itself and asks again every minute, without counting a remediation loop; a stop wakes that wait at once. A start or stop that lands while a stage is ending is no longer lost, a spec auditor left half-launched is finished with its recorded inputs instead of being started again, a single auditor's record is keyed by its requirements, and `spec_loop` reports store failures as `agent-tools/internal`.
- Spec audit packet (library only): the auditor packet gains the specSha256, traceability matrix, document manifest and test logs within 40% of the auditor's window, packed greedily by subsystem into shards when larger, and a verdict resolver treats a non-CLEAR pr-review, a missing shard report or document drift as a gap. The production loop back to S3 and the report collection are pending tickets 431c6def and 525247f0.
- Spec audit reports (library only): each chat's latest `report_to_parent` is now kept on disk as sent (up to 64 KiB, tail kept), and that store is the production source the spec audit port reads auditor verdicts from. An auditor's progress note keeps its shard pending; a report with a `VERDICT:` line or a completion counts. Wiring the port into the running spec loop is pending ticket 431c6def.
- Fix: outstanding doc debt now hard-blocks the spec audit and closeout. While a project has living documents owed an update or drifted, the spec orchestrator's audit and closeout, spec audit dispatch, and completing a project or an item that owns them are refused. The refusal names each owed document and how to clear it (update and land the document, publish the artifact revision, or a Manager or admin exempts the commit before it lands). There is no override. Completion is refused at one shared write path, so `work_outline_set_status`, the `work_outline_admin` status step, queue tools, merged-PR auto-completion and Linear sync are all held (the automatic ones leave the item as it was and log the refusal). The user's own UI status change is exempt for now. While a land is still being checked for doc debt (a durable marker saved with the land, cleared once the owed rows are recorded), the same gate refuses with a retry-shortly message, so a completion cannot slip in before the debt is recorded. If recording a land's doc debt fails, the gate stays closed and names the commit while it is retried, later lands of that project wait in order, and a Manager or admin can release it with `living_doc_register` `op: exempt` naming that commit.
- Agents: a Manager can start the Manager of a project inside its own project (`create_chat` with `standingRole: "manager"`, or `adopt_manager` in `work_outline_admin`), and move chats inside its project under itself or another project chat (`reparent_chat`). The new Manager reports to the Manager that started or adopted it. Cycles are refused, and a Lead or Manager chat moves only under a Manager. A Manager under another Manager runs its own Leads and Workers (depth counts from the nearest Manager), and an adopted Worker leaves its task item for the project it manages. An admin chat can reparent any chat in its Space, but each change waits for your approval in Needs You.
- Chats: the chat menu has "Move under <Manager or Lead>" and "Detach from parent chat". A Lead or Manager chat is offered only Managers.
- Let a Lead and its Workers read the project's pinned plan and Living Docs: `artifact_get_plan` falls back to the nearest ancestor's pinned plan (`inheritedFromItemId`) and returns the project's ledger rows as `livingDocs` (all rows for a Lead, Manager or admin; rows owned by the caller's item or an ancestor for other roles). Registering stays Manager, Lead or admin.
- Fix: a Lead's Workers are no longer read-only. A Lead's own runs are restricted to read-only at dispatch, like a Manager's, while its stored sandbox stays within the Manager's and caps its Workers, so they can edit, run commands and build. This holds for a Lead's first run and for hand-off successors.

## [0.3.2]

- Fix: Mast's quota caps never stop a message you type. At 100% of the hard cap, or past the freeze cap, a message you send from the composer or the side chat (or queue from them), a Required Actions "Reply & resolve" and an answer to a plan question all go out on the chat's own route instead of showing "Provider request held"; the chat gets a non-blocking note (also when Mast cannot check the quota at all), and a refusal from the provider itself is shown as its own error. The caps still hold agent-led work: notes and `send_message` from other chats, auto-continue nudges, orchestrator wakes, worker launches and swaps, reviewer dispatch, scheduled runs and Required Action auto-replies. A turn now carries an explicit origin (`user` or `agent`); one that does not say is agent-led, and anything another chat sent or an automatic message stays agent-led whatever it claims.

## [0.3.1]

### Highlights

- Space context profiles compile instructions by role, tier, and owned path. Mast applies supported launch capabilities per harness and records delivered instruction bytes in turn diagnostics. Omitted sections stay available through the MCP context slice.
- Autonomous runs use a lean launch tool policy and compact MCP schemas. Unconfigured Worker chats resolve the Worker catalog across harnesses.
- Autonomous workers hand off earlier as context grows. Automatic continuation targets the assigned worker; side chats remain available for investigation.
- Automated deliveries stay out of the composer queue, so Needs You reflects messages that require the user to act.
- See the [measurement rollup](docs/internal/performance/token-efficiency-rollup-0.3.1.md) for the baseline, investigation results, and open measurements.

### Release details

- Autonomous workers start with a smaller tool set on every harness, chosen by one shared policy (core tools plus subagents; a Space profile's `capabilities` replaces it and `extraTools` adds to it). Claude Code gets `--tools Bash,Read,Edit,Write,Grep,Glob,ToolSearch,Agent`, losing WebSearch, WebFetch, TodoWrite, NotebookEdit and Skill unless listed in `extraTools`. Codex gets matching `config` flags (shell and subagents on, web search, browser and computer use off). Antigravity and OpenCode cannot restrict tools natively, so Mast logs that once and leaves them as they were. `claudeRestrictTools: false` on the task spec opts an item out everywhere.

- Quota: Balanced failover now selects the provider with the most headroom below its hard cap whenever every eligible provider with room is at or past the soft cap (breaking ties by keeping the current provider), instead of staying stuck on a more-saturated current provider; when a provider below the soft cap exists, providers past the soft cap are skipped even if the previous current provider dropped out. Each provider's hard cap remains absolute.
- Quota: Verified Claude usage-endpoint throttling now keeps a recent verified reading usable for up to `reservation_ttl` (10 minutes by default, capped at 15 minutes) from its original observation — keeping every in-flight reservation active across the entire window — and can seed a cold broker from the token gate's verified cached reading for the same login generation.
- Quota: in-flight reservations that a fresh usage reading already counts are dropped after a 60-second settle, so a provider at 94% with a few launches in flight is no longer held as if full. The "capped" note never shows a total above 100%.
- Quota: a cap of 100% now holds work only when the provider is actually exhausted; in-flight reservations and the launch cost no longer count against it.
- Quota: a Claude usage reading with only a Week window (a plan with no 5-hour limit, or an idle one) is now a complete reading instead of an incomplete one that holds work.
- Quota: one exhausted Antigravity model family, such as Gemini Models · Week, no longer caps the whole provider in status, wake lines and failover. The family with the most room speaks for the provider, and a launch is still checked against its own model's windows.

- Quota failover (`11ebdcb7` / `1a83f6597`): balanced-failover notes now explain why a launch moved using directed-rounded usage figures and exact cap-edge inequalities (distinguishing sticky current-provider preference, stale readings, missing readings, sign-in errors, and hard-cap limits), reviewers stay on their assigned harness whenever it still fits under its hard cap while remaining checked at send-time admission, and `quota_status` includes `current` and limiting `win` within its 700-byte budget; added the retrospective failure matrix, post-rebuild smoke checklist, and replay/restart/cancellation unit tests.
- Build revision provenance (M0): `crates/engine/build.rs` now falls back to `git rev-parse HEAD` (watching only Git refs so unrelated UI edits do not rebuild `mast-engine`) whenever `MAST_USAGE_BUILD_REVISION` is unset or `unknown`, and `scripts/run_release_tests.sh` stamps installed release-test builds via `scripts/build-revision.sh`, ensuring turn and model-fit run records report the build's commit SHA instead of `unknown`.
- Artifact render checks (W1): added a `mast-ui-driver` scenario (`crates/ui-driver/scenarios/artifact-render-check.yaml`) and an `artifact_render_check` step that routes the tool through the embedded engine to the UI's render-request subscription. The driver stubs the renderer (a fixed 1x1 PNG, no display in the sandbox), so it covers routing, the 4 KiB reply cap, bounded warnings, the saved PNG path and no inline payload, but not the real offscreen render.
- Token-efficiency reporting (W6): extended `scripts/analytics/token-efficiency-report.py` with unbounded `>300`-line whole-file `Read` metering (`read_metrics`) and `--since-ms`/`--until-ms` transcript window filtering, and recorded the W6 pre-landing baseline and interim §5 evaluation in `docs/internal/performance/w6-measurement-0.3.1.md`.

- Analytics (v0.3.1 M0): added the read-only, stdlib-only `scripts/analytics/token-efficiency-report.py` report generator (isolated `python3 -I`, deterministic aggregates for cache read/write/uncached splits by role and task class with incomplete-telemetry coverage/gap reporting, rejection of overlapping bundle/`turns.csv` inputs, requests per task, per-request context percentiles, fresh-chat starting load, Mast tool payload sizes, and local Claude transcript tool-byte/carried-share/repeated-read breakdowns) with unit tests in `scripts/tests/test-token-efficiency-report.py`, and published the v0.3.0 baseline and `build_revision = unknown` release-defect finding in `docs/internal/performance/token-efficiency-baseline-0.3.1.md`.

- Quota: A per-Space and per-project **Ignore quota limits** switch (Settings → Accounts → Quota caps, with an optional expiry that defaults to 24 hours). While on, Mast skips every quota check for chats and launches in that scope (caps, in-flight reservations, readings, the login check and rerouting) and takes no reservation; chats run on their assigned provider and the provider's own error reaches them unchanged. Other Spaces and projects keep their caps. Launch notes say "Quota limits overridden for …" and the Quota caps section shows an "Override active" badge.

Artifact render checks now cap replies at 4 KiB and return local PNG paths with bounded diagnostics.

Autonomous Tier-1 workers now get guidance on sliced plan and state reads, bounded source reads, diff summaries, and delegated exploration.

- Context profiles: a Space can keep `.mast/AGENTS.md` and `.mast/context.toml`. Mast splits `AGENTS.md` into tagged sections, selects them per role, tier and owned paths within a token budget, and puts the result at the head of the worker packet's third layer. Sections left out stay readable with `context_read_slice` (`agents:<heading>`). Interactive chats receive nothing extra unless the Space opts in. See `docs/guide/context-profiles.md`.
- Context profiles: `[profile.<role>]` in `.mast/context.toml` now sets launch preferences (capabilities, MCP servers, settings sources, memory index) for Claude Code, and for Codex, Cursor and ACP harnesses where each has an equivalent. A name a harness cannot honour, including an unknown capability, is logged once and ignored; it never fails the launch. Per-section bytes of each compile are recorded in the usage diagnostics for the active turn and replaced on recompile.
- Context profiles panel: the **Context profiles** section on the Space root page in the Work Outline shows each role's compiled slice and token count and edits the Space's `.mast/AGENTS.md` and `.mast/context.toml` in place. Saves are atomic, refuse a file that changed on disk since it was loaded, and are read-only for files that are oversize or not UTF-8, and refused for symlinks and directories.
- Autonomous worker and review runs now compact early on Codex as well as Claude Code, at 85% of the selected context window. Harnesses without a native compaction setting are unchanged.
- Autonomous Claude workers now compact early at 85% of the effective window whatever window is selected (the default 200k included), and Codex workers with no selected window use the model's default window.
- UI: the right sidebar "+" menu has a **Work item** entry that opens the chat's work item as a full item view in a right-sidebar tab. A second choice focuses the existing tab instead of opening a duplicate, and the entry is hidden for a chat with no work item. Tabs do not persist across a restart, and a reassigned item opens a second tab.
- UI: the right-sidebar Work item tab now paints the same panel background as the other right-sidebar tabs instead of the page surface.
- `create_chat` takes a context window in any spelling a harness lists (`200k`, `200K`, `250k`, `1m`, `200000`) and stores the model's own choice id (Claude Code `200k`, Codex `200000`); sizes the model does not offer are still refused, listing what it does.
- `create_chat` no longer hides a quota failover: the result carries `requested` (harness and model asked for), the actual `harness` and `model`, `failedOver`, and a `failover` object with the reason. The chat row records the move (`launchFailover`), and a replay of the same key reports it again.
- A Lead (always read-only) now starts workers with workspace-write by default, on any harness including Antigravity, so balanced failover can pick Antigravity under a Lead. The Lead stays read-only, there is no setting, and every other parent keeps the "no wider than parent" rule.

## [0.3.0]

- Work queue: items whose completion is a landed commit now read as done in `work_queue_read` and the health probe once their merge commit is on the target branch.
- Archiving a chat (the MCP `archive_chat`, the UI, and the automatic worker archive) cancels the build jobs it waits on: a job another chat still waits on only loses the archived chat, owner included, and is cancelled when no waiter is left. A hand-off successor keeps the jobs, and engine start cancels jobs whose owner was archived while it was down.
- Merge queue: overlapping ticks run one at a time, and cancelling a request that already landed reports `AlreadyLanded` and changes nothing.
- Builds: the dev demo, e2e smoke, the installed-profile check and remote Cargo stamp their checkout revision, `package-macos.sh` and the installed-profile check refuse an unknown one, and `install-linux-app.sh` prints the stamped build command. Builds made by other means are not stamped.
- Remote Cargo: `select` counts the test selection under the slot lock after `--checkout`, before a job starts; every job writes atomic start and completion receipts (a killed job gets exit 137), and `consume` hands each completion to one owner exactly once.

- Instruction supersession: every hand-off successor (dialog and `hand_off_orchestrator`, automatic Manager and coordinator, credit fallback, context swap) gets the project's directive list with In force, Proposed (not in force) and Retired sections, and a Manager or Coordinator status has its Decisions and Standing preferences bodies replaced by a pointer to it. A running chat gets later changes with its next message: Claude takes an envelope version 2 revision in place, Codex, Cursor and older hosts get a system message. The status requests ask the chat to check `directive_list`, and a coordinating chat is reminded once when your last message looks like a new rule.

- Directives: Mast raises one Needs You card per project while directive changes wait for your review (it is an FYI item and never banners), and closes it when nothing is left to review. It also posts a notice when changes citing you confirmed themselves after 24 hours or an unreviewed proposal lapsed after 7 days. A project can skip the review card for changes citing you; they stay in force and confirm on the clock, and only you can turn that on.
- Work Outline: a project's item page, and the Space root page, have a collapsible **Directives** section after Instructions. It lists the rows in force, the ones awaiting your confirmation (with a countdown to the 24 hour confirm or the 7 day lapse) and the proposals that are not in force, with Confirm, Edit, Undo, Reject, Retire and Accept anyway on each row, "Which holds?" choices for statements that contradict, the state of each copy with Dismiss where a copy cannot be retired, and Scan for directives. A project also has a **Skip review for changes citing David** toggle. The section stays closed unless you opened it, and opens once for the session when rows are waiting and you have never chosen.
- Needs you: the directive review card shows what changed since the last approved hand-off in New, Dropped and Changed groups, with Confirm, Edit, Undo, Reject, Retire and Accept anyway on each row, **Accept all**, **Accept David's only**, **Open diff** and **Review later**. Accept sends exactly the rows the card showed. **Open diff** opens a table of the old and new wording, the state of every copy with Dismiss where one cannot be retired, what the successor was told, and "Which holds?" choices. The hand-off dialog shows the same changes with an **Accept all** checkbox, checked by default, that approves them before the hand-off; the hand-off goes ahead even if that review fails.

- Directives: a new guide page, Directives (`docs/guide/directives.md`), explains what a directive is, In force, Proposed and Retired, the review card and diff view, the 24 hour confirm and 7 day lapse, the skip-review switch for changes citing you, the hand-off dialog, how copies in memory notes, documents and instructions are retired, import and owed document updates. An operator runbook (`docs/internal/directives-runbook.md`) and a manual behaviour check for the 0 of 6 successor test (`docs/internal/directives-behaviour-check.md`) are added. Documentation only.

- MCP: compact tool schemas and role-scoped catalogs (Worker, Lead, Manager) re-read from the engine; adds an Antigravity schema probe example.

- Add read-only `quota_status` agent tool (Manager/Lead only) and `mast agent-tool` CLI to call agent tools from a shell.

Mast now keeps local task and review records, including token totals and build provenance when known. Run `mast stats --format json` to read task runs, terminal attempts, review findings, and scored outcomes. Committed landing and review observations are recovered after a restart.

Model statistics now distinguish review acceptance from confirmed landing,
show recorded operation and device evidence, and separate gate reruns from
infrastructure retries. Older ledgers keep their scores and show gaps where
the new evidence was unavailable. `mast stats --format json` also reports each
run's `successor_chat_id` and `link_kind`, plus `handoff_operation_id` for
hand-offs (`unknown` when no operation was recorded). A replayed hand-off to
the same successor is recorded once, and a run that handed off more than once
shows only its newest hand-off.

- Work Outline: item pages use one collapsible section per block (Required actions, Chats, Items, Queue, Waiting, Models, Description, Instructions, Artifacts, Documentation, Integrations, Manager, Execution and the rest), each with summary chips on its header, grouped Work, Models, Context and Project, with Expand all and Collapse all. Mast remembers which sections you opened or closed per kind of item (Space root, project, item) on this device. A new Models section shows each launch role's model, effort and context window with where each comes from, and edits them with Inherit, Auto or a value; a project's Manager shows its worker model as a chip that always matches the Worker row. Start Chat opens on the role's resolved default and says where it came from. The Tracker groups its sections under Attention, Work and Maintenance, adds a Needs You section for questions waiting on you, and moves Wake settings into Maintenance. The sidebar's Required actions entry reads Needs You, and a Settings entry sits beside the account menu.

- Work Outline: the Models section suggests a model per launch role from what your own runs have done. Each suggestion says why, how many runs back it, and how confident it is, and Accept writes it as the setting while Dismiss hides it until the evidence changes. Suggestions come from the project's runs first and otherwise from the whole Space, marked "from all projects". `model_stats` gains a `recommendations` section and a new `get_model_recommendations` RPC serves the same engine to the UI; both only read the ledger, so older readers are unaffected.

- Work Outline: model, reasoning effort and context window can be set per launch role (worker, reviewer, verifier, lead, manager, coordinator, assistant) on the Space, a project or any item, with the user-only `setRoleModelDefault` mutation (`role-model-defaults-v1`). Each field resolves through the nearest level, the legacy default-model and window settings stay in step, an effort or window the harness lacks is adjusted with a launch note, and review dispatch swaps a same-family Reviewer default for another signed-in family and records it.

- Details: the Space root and project pages group their sections under labelled headings and open with every section collapsed except Chats and Queue; section headers take focus and toggle from Enter or Space, and a section that closes folds its expanded children too.
- Models: the role context window applies on every harness whose model lists a window option (Claude Code, Codex, Antigravity and any other whose catalog does), a window above the model's largest launches at that largest with a note, and any other size the model does not offer is rounded up to the next size it does, with a note, and the "Codex only" tag is gone.
- Pricing: the `haiku` alias prices as Haiku 5.5.

- Antigravity chats are now checked against quota. Mast tracks the single default Antigravity login (`~/.gemini`) and enforces each model group's own windows, such as Gemini Models or Claude and GPT models, so one exhausted group does not block models in another. Managed pins or `GEMINI_*` / `GOOGLE_*` overrides are held instead of started unchecked, and **Settings → Accounts** and the menu bar show the per-group windows.

- Approved-build recovery: a reviewer's approving verdict is now stored with a pending build request, keyed by work item, commit and suite, and a sweep that needs no chat starts exactly one build from it after a restart, a missed notification, a replayed verdict or a duplicate wake. New tools `approved_build_verdict` (reviewers) and `approved_build_control` (Managers: freeze the suite, retry a build), and a build queue store version 2. Build wakes already queued are no longer queued twice.

### Engine follow-ups (batch E)

- A command's exit now wakes the successor of a coordinator that handed off without a standing role (the hand-off record is followed), and the successor's prompt says so.
- The role-less coordinator memo is cleared only when its inputs change (outline, Chat or standing-role rows), not on every session write.
- Spec loop: files at the repository root count as no subsystem, a worktree git cannot read raises one Required Action at closeout, the worktree read is async-safe and takes no git locks, and a direct put never overwrites an unreadable orchestration row.
- Worker launches give their quota reservation back when the launch fails, and a launch the broker moved to another provider says so in the reply. The quota estimate file is written without holding its lock.
- Tests: launch wiring with a fake quota gate; an `EngineCore` drop releases the context-swap hook.

- `send_message` takes `holdUntilWork` for instruction-only notes: the note waits in the recipient's queue without starting a turn, and rides the next turn that starts or steers for that chat, ahead of the message that started it. Each held note keeps its own transcript entry and header, and the user's own message is never merged with them. A sender's earlier queued notes now travel in order with its next actionable message, and a message's transcript entry keeps its own text even when the provider prompt folds other rows ahead of it.

- Usage: a cached account list (`check-quotas.py --cached`, and every list between Accounts page refreshes) no longer goes blank a minute after the last read or after an engine restart. It shows the last fresh reading up to 30 minutes old, including the quota broker's Claude reads.

- Quota: Verified Claude usage-endpoint throttling no longer discards a recent good reading. Its original observation time, including account-cache reuse, still bounds admission to three polling intervals (normally 270 seconds). Retries never renew that age. Expiry, window resets, auth failures and detected login changes invalidate the reading; expired windows disappear from headroom bars. Other provider failures, genuine caps and incomplete readings still hold delivery.

- Mast now recognizes Claude Team seats when verifying quota. A Team member with available usage can start or resume work on their assigned Claude login.

- Usage: a rate-limited Claude usage read no longer comes back as an empty result. Reads of one sign-in share a minute-long reuse window. After a 429 the sign-in backs off for 2 to 30 minutes and keeps its last good reading for up to 30 minutes. Past that, the account list warns "usage unavailable: usage service rate limited". A 429 or server error no longer rotates a saved account's token.

- Quota: Codex turns are no longer held forever on plans whose usage has only one window (for example a business plan with just a Week window). A window the plan lacks is skipped, a window with no usable figure is an incomplete reading, and the 85% cap applies to whatever windows arrive. An incomplete-reading hold now names the plan and the windows that did arrive.

- Automatic hand-off: a coordinating chat's context is judged at the most its harness session has reported, so a Claude chat that compacts mid-turn at its chosen window (about 87 percent of it) no longer compacts forever without handing off. A chat that compacts after its status request is handed off at once.
- Context windows: a Claude worker, reviewer or role chat started without a Context Window choice now runs at 250k instead of the 1M window it inherited.
- Sidebar: a pinned chat stays pinned when a Manager hands it off with `sourceChat`, or when a scheduled task rotates its chat. The pin moves to the successor.

- Directive ledger (instruction supersession, IS-T1): the rules, decisions and preferences the user states are stored once as directives with an id, a source and a status. Only the user approves them. A directive citing the user's own message is in force at once and confirms itself after 24 hours, while an agent's proposal never applies unreviewed and lapses after 7 days. Superseding a directive retires the old one, and the conflict matcher catches stale copies. New agent tools `directive_propose`, `directive_list` and `directive_record_copy` (not in the Verifier catalog), RPCs, `supersedesProposalId` on instruction proposals, and capability `directive-ledger-v1`.

- Directive copies are retired with the directive (instruction supersession, IS-T4). When a directive is replaced or expires, the copy of its wording in a Claude memory note is bannered by the device that owns it, inside that project's memory directory only, and put back if the replacement is rejected. A copy in an artifact or repository document gets an owed-update line in the next hand-off prompt, and the line goes away once the document stops holding the old wording. A Work Outline instruction that holds the old wording gets a proposed edit or removal for you to approve; nothing is approved automatically. The directive update a running chat receives now lists each retirement and what it still owes, in the same single message. A dismiss action leaves a copy as it is. An import scanner proposes the rules already written in Manager status, instructions and memory notes, and flags pairs that may contradict. Capability `directive-retire-v1`.

- Fixed the five tests that failed under `cargo nextest run`: three approval-ledger tests and the completion-report stamp test were stale after Auto mode and auto-continue changed, and the peer approval-ceiling test raced its own pending-question registration. Test-only changes; no behaviour change.

- The menu bar no longer shows old usage as current. A reading that could not be refreshed is marked stale in the menu, tooltip and near-limit warning, is dropped after 30 minutes, and failures show a fixed reason instead of the raw error. A login that reports a note such as "token expired" shows it instead of an old reading.

- Parent-to-child `send_message` relays now wrap the message with a prompt to reply via `report_to_parent` instead of `send_message`; chat-to-chat messages between non-parents keep the `send_message` reply wrapper.
- `message_source::classify` now parses both the new `report_to_parent` envelope and the legacy `send_message` envelope (including Manager and personal assistant role notes), keeping transcript rendering, previews, and automated-queue filtering compatible.
- `send_message` targeting the caller's own parent chat is now refused with an error pointing to `report_to_parent` so `completion` and `finalHandback` are not silently dropped.

- Provider quota is now enforced per host and per login. Turns on a per-project login are admitted against that login's own usage instead of always being held, a different login on the same host keeps its own budget, and a held turn names the login and what to do. An expired access token is held with its own reason and resumes after a fresh usage check succeeds.

### Re-sync questions surface in Needs You

- When documentation re-sync finds a discrepancy it cannot settle (who approved a change, what it covers, or whether it supersedes the pinned plan), each question is now raised as one Required Action on the project and listed in the project's re-sync details. This works when the run proposes no plan edit.
- A repeated check reuses the open request instead of adding another, and a failed retry keeps the questions. A run with no change and no question raises nothing.
- Your answer is recorded on the request and sent to the next re-sync as decision evidence. The pinned plan changes only through a proposed edit shown in the re-sync details.
- A question stays open until it is answered, or until a later successful check or an applied edit no longer needs it; Mast then closes it as superseded. A failed check keeps every open question. Closing a request without an answer means the question is not asked again.
- A re-sync job can now read `needsDecision`.

- Scheduled tasks: the context-heavy rotation of a task chat now reads the largest context the session reported, so a chat that compacted after crossing the limit still rotates on its next run.

- Make the engine test baseline reliable: tests that set process-wide environment variables (`PATH`, `HOME`, `SHELL`, the Work Outline kill switch) now fail fast with a pointer to `cargo nextest` when run in a shared process, instead of making hundreds of other tests fail under plain `cargo test`. nextest runs `provenance_budget` exclusively, and the release testing guide names `cargo nextest run` as the full-suite baseline command.

- Claude workers, reviewers and role chats started for a work item now default to a 200K context window instead of 250K, so they need no 1M model, avoid long-context pricing and their subagents stay at 200K. Choose 250K or more with `contextWindow` or the Context Window picker; 200K is now listed there.

- Context windows: a Claude chat with no Context Window choice (or "Default") now runs at the 200K window. The Claude CLI gives Opus 5.5 and Sonnet 5.5 a 1M window on its own, which composer chats, scheduled tasks and chats started without a work item inherited, so a session could grow to about 870K and re-send all of it on every tool call. The window Mast records is also held to the limit in force, so the context meter, the automatic hand-off and the context-swap governor measure against the chosen cap instead of the model's full window.

- Claude chats now run with at most 2 subagents at once and 8 per session, so a worker or reviewer can no longer fan out into dozens of full-context subagents. Set `CLAUDE_CODE_MAX_CONCURRENT_SUBAGENTS` or `CLAUDE_CODE_MAX_SUBAGENTS_PER_SESSION` in Mast's environment to change them. Review prompts Mast writes now tell the reviewer not to start subagents.

- Orchestrators: routine worker updates are now batched into at most one wake every 2 minutes instead of every 45 seconds, since each wake re-reads the orchestrator's whole context. Approvals from autonomous workers still arrive at once.

- The Linux tray menu now stays within the screen. Long labels are shortened to 40 columns and a submenu shows at most 12 rows, with the rest on further pages, so the menu is not split into columns on small screens. Menu items keep their identity when the menu refreshes.

- Dispatched reviewers, spec audits and their hand-off successors now get the Verifier tool list from the chat's own stored role, even on a Worker's item. `create_chat` takes an optional `role` of `verifier` or `reviewer` to start a narrowed review chat.

### W2-T4: instruction channel and account pins

- Pi, Grok, Devin, Hermes and opencode receive Work Outline instructions on the first prompt of a new session (instruction channel `FirstTurnPrompt`). The envelope is re-sent only when its revision changes.
- A revision change on those harnesses starts a fresh session only after the user confirms the context reset (`FreshSession`). Nothing is discarded automatically.
- `create_chat` with `workItemId` reuses a chat only when it matches the explicit `harness`, `model` and `accountId`. An `accountId` must be the caller's own managed account for that harness, and the engine refuses any other.
- A `/command` first turn that needs Work Outline instructions is refused rather than sent without them.

- Autonomous workers (child chats whose task spec sets `requiredReport`) get stricter rails. Approvals wake the Manager at once and are declined after `approvalTimeoutSecs` (default 10 min), except host-admin prompts such as `sudo`. Silent or looping workers raise notify-only `workerStalled` wakes. Auto-continue is on by default, and edits outside `ownedPaths` are flagged once in the worker's next report. Interactive and parentless chats are unchanged.
- `report_to_parent` with `completion` stamps the parent's copy with the worker's token totals (`inputTokens`, `cachedInputTokens`, `outputTokens`, `turns`, `toolCalls`).
- ACP agents (Devin, Hermes, Pi, Antigravity) now error out after 45 s with no first response to a prompt, in every chat. Grok keeps 30 s, and `MAST_ACP_PROMPT_STALL_MS=0` turns the bound off.

- Add the durable build queue engine (`crates/engine/src/build_jobs/`): a `build-jobs.sqlite3` store, a round-robin scheduler with identical-queued-job coalescing, per-host slot profiles (three desktop slots `a`/`b`/`c`, one runner during cutover), `50/15/12 GiB` disk gates, an exclusive quiet-window lease for benchmark timings, restart recovery of detached supervisors, SSH execution through `scripts/remote-cargo.sh` with lazily created slot checkouts, and batched completion wakes. Adds the hidden `mast build-job-supervise <job-id>` subcommand. The `build_*` agent tools and the Builds panel build on it in later changes.

- Agents: add the `build_enqueue`, `build_status`, `build_list`, `build_wait`, `build_log` and `build_cancel` tools. A command that matches no Space approval rule waits for your approval on a card that shows the whole command. Queued builds accept a fixed list of Cargo flags, are refused in read-only chats, and are shared only within a Space.
- Agents: Worker and Verifier tool lists are enforced by the engine on agent tool calls. Verifier chats get a read-and-review list without `run_command`; they can read builds only for chats on their own work item.
- Builds: the build queue is off until `build-queue.json` in the engine data dir describes a build host. Slot checkouts are now moved only inside the host's slot lock, and a start whose answer was lost is fenced on the host before it is retried, so a build host can be shared safely.
- Builds: `remote-cargo.sh status` and `stop` no longer report a job that finishes while they are checking it as dead, which could mark a successful build `lost`.
- Agents: `report_to_parent` completions can name a changelog fragment, changed docs and published artifacts; the reviewer sees them in its prompt. Invalid pointers are dropped without losing the completion.

- Orchestrating: workers started with `create_chat` take a path lease on their item's `ownedPaths`. Up to 4 workers per project run at once when their paths are disjoint. A launch whose paths overlap a running worker, that would be a second writer of a hot path (`Cargo.lock`, the workspace `Cargo.toml`, `crates/proto/**`, `tool_catalog.rs`, a crate-root `lib.rs`, `apps/mast/src/main.rs`), or that would be a fifth worker is refused with `Path lease: queued behind <work item>: …` and can be retried once the holder finishes.
- Orchestrating: with worker worktrees on, only a `WorkspaceWrite` implementation worker gets a pre-created `.worktrees/<label>/<slug>` checkout, and its branch is now `work/<slug>` (never `mast/*`). Read-only chats, Managers, Leads, reviewers and spec auditors start in the shared checkout with no worktree setup before their first turn.
- Orchestrating: a `trivial` task that owns one or two files and touches no hot path is a `DirectSingleAgent` launch: one worker, no Lead.

### W3-T4: worker context packets and `context_read_slice`

- A Worker's `artifact_get_plan` returns its own context packet instead of the whole plan: the Worker role prompt and tool list, the item's instructions, the plan's contract sections, the project-memory rules (from `project-memory.md` in the project's artifact folder) whose scope intersects the task's owned paths, and the plan section that names the task. Structured (JSON) plans are cut by ticket and contract; a plan without sections is returned whole with a note. Other roles still get the full plan.
- Packets are ordered from most static to most dynamic (role prompt and tool list, instructions, frozen contracts, memory rules, task slice; the tool schemas themselves stay in the session's own tool list rather than being repeated), so consecutive tasks of a wave share the longest prompt-cache prefix.
- A packet over its tier cap (Tier 1: 3,000 tokens, Tier 2 and Tier 3: 6,000) is refused with `PacketOverBudget`; the Lead or Manager splits the ticket first.
- Tier-1 packets carry an operating protocol covering initial reads, parallel tool calls, hypothesis checks, and what to checkpoint. Tier-3 packets get no scaffold and a memory section capped at 200 lines.
- The packet's instructions are the leaf worker's view of its Work Outline instructions: they drop the built-in Manager role entry and entries marked `[orchestration]`. The stored revision and the delivered envelope are unchanged.
- New `context_read_slice { target, maxTokens?, reason }` reads `plan` or `plan#<heading-anchor>` cut at heading boundaries, with a stable `replayId` and a `nextAnchor` when more follows. Each call records a `context_slice_pull`.
- A leaf worker chat (parented, required report, Implementer, TestAuthor or DocWriter) cannot `read_chat` a sibling and may read at most 6 messages of its recorded handoff predecessor. Other roles are unchanged.

- Add the engine merge queue (`crates/engine/src/merge_queue/`): durable land requests (`merge-queue.sqlite3`) with an early `git merge-tree` conflict check, one land at a time per target ref, a build of the merged commit through the build queue, changelog fragment folding, a required review verdict, a compare-and-swap ref update and a queryable landed record. Adds cross-family reviewer selection to `review_dispatch.rs`. Neither is wired to agent tools yet.

- Let the merge queue release waiting work: an item whose prerequisite has the `landed` completion is offered once the merge queue lands that prerequisite, without a pull request (`work_queue_with_landed`). Every land attempt now ends in one typed `TerminalResult` (chat, item, tested commit, outcome, harness/model/effort and reviewer) for a pluggable `TerminalSink`, and `ReviewDispatcher` has a completion hook with a `LandPlanResolver` seam for submitting land requests. No resolver is installed yet, so nothing submits on its own.

- Add the Space Builds panel: a **Builds** block in the running-chats popover lists the build queue's active and recent jobs with status (`queued #2`, `building`, `passed`, `failed · exit 101`), timing, the owning chat, **Log** (last 200 lines) and **Cancel**, plus a quiet-window indicator. Chat rows in the Overview tree (compact rows too) and the sidebar session list show `queued #N` / `building`, including for finished turns not yet read, and an idle chat waiting on a build counts as "idle · N background running". New local RPCs `WatchBuildJobs {spaceId}`, `CancelBuildJob {jobId}` and `BuildJobLog {jobId, tail?}`; nothing is drawn unless a build job exists.

### Worker continuation by hand-off

- `create_chat` / `chat_launch_child_for_item` for an item whose worker (a chat you created) stopped on an error, such as a usage limit, now continues that worker as a hand-off: the successor keeps the assignment, lineage, worktree, model, context window and Auto choice, the old worker is archived only after the successor starts, and its workers and pending wakes move over once. A worker that is running is never duplicated, and an idle worker is still reused as before. Name a harness or model, or pass `newChat` (`separate`), to start a separate reviewer or parallel assignment instead. If the hand-off does not start, the old worker keeps the assignment and the error says so.
- `hand_off_orchestrator` accepts `contextWindow` and `modelOptions`, so a successor made by an agent gets the window it asked for. Without them it inherits the source chat's options.
- `hand_off_orchestrator` accepts `sourceChat`: a coordinator or Manager hands off a stalled chat it created, or one on an item in its subtree or project (a worker at its usage limit that cannot run a turn). The successor takes that chat's item, configuration and permissions, never the caller's; the stalled chat is archived once the successor starts. Not for Manager or assistant chats.
- The credit-limit successor is a real hand-off: it records lineage, moves the stalled chat's own workers and wakes, and still keeps the stalled chat. A chat that already handed off, or that holds a standing role, gets a plain successor as before.
- A chat's parent follows recorded hand-offs through archived chats (`live_parent`). Hand-off and its replay move every live chat under the source, including ones made or restored later, to the successor; successors copy the live parent; chats left under an archived predecessor are repaired when the engine opens.
- Cherry-picked from `david-rolling`: 394255ceb (the hand-off dialog's model options reach the successor) and 939a03af6 (its test), now on this branch as 7599eeaa9 and 50ddcebd9.
- Known limitation: a worker that stopped is continued only while the engine still knows its last turn errored. After an engine restart the worker has no session, so a launch for its item starts a second chat instead of continuing it; the fix is planned for the next stage.
- Not in this change: the hand-off dialog's success notice and an "Open successor" entry for an archived source (E3), and the peer-created coordinator parent link (F).

### Worker continuation, stage 2

- `whoami` and `get_chat` show a `remoteParent` (`{peerId, chatId}`) and a note for a chat a paired device created on this engine. Its `parentChatId` is null by design (the parent lives on the other device); `report_to_parent` still works and reaches that chat, and chats the coordinator starts here report to it locally. A new `GetRemoteParent` RPC serves it.
- A credit-limit successor, and a stopped worker continued by a launch, are titled "<source title> (continued)" so they are told apart from the chat they continue. A hand-off from the dialog or the tool keeps the source's title, as before.
- Not done yet: the Hand off dialog's success notice and an "Open successor" entry for an archived source.

### Worker continuation, stage 3: Open successor

- A chat the Hand off dialog archived has an "Open successor" row in its chat menu and its outline row menu. Chats now carry `handOffFrom` (the chat they continue), read from the hand-off record the engine already writes, so a view can find a chat's successor.
- The Hand off dialog confirms with a small notice ("Handed off to a new chat", with an Open action) that dismisses itself or on click. The notice is a reusable Shell-level strip.
- A reply lost on its way back no longer shows "failed" when the successor was made: the dialog checks for the chat its operation derives and closes as a success.

- Accounts: show per-model weekly windows for Claude Code (Opus, Sonnet, Fable, overage-included weekly, extra-usage credit budget) and every Antigravity model group (Carbon, Neon, Hydrogen, Argon, Flash) instead of only the first Argon bucket.
- Agents: tag quota errors from ACP agents (Antigravity, Grok, Devin, Hermes, Pi) and opencode with `usage_5h`, `usage_weekly`, `usage_limit` or a transient `rate_limit`.
- Security: task workers (workspace-write child chats with an implement, test or docs task) start their agent with an allowlisted environment on Claude Code, Codex, Cursor, opencode and the ACP agents: only the assigned account home and scoped `MAST_AGENT_TOKEN`; other providers' keys, other accounts' homes and OAuth refresh tokens are dropped. Managers, Leads, reviewers, admin and interactive chats are unchanged. `MAST_WORKER_ENV_PASSTHROUGH` re-admits named variables except the control variables, inherited token and refresh tokens; parentless chats are exempt; proxy variables and `SSH_AUTH_SOCK` are kept.
- Accounts: Antigravity home variables: Mast sets both `GEMINI_HOME` and `GEMINI_CLI_HOME`; the installed `agy` CLI ignores both, so they do not isolate `agy` by themselves.

### W4-T2: quota broker

- New `mast_engine::quota_broker`. It is not wired into orchestration yet, so Mast's behaviour does not change.
- It defines the probe and local-usage fallback interfaces and a `poll_due` step with 90 s (180 s for `agy /usage`) intervals that does nothing while orchestration is inactive. There is no production probe, fallback or poll loop yet. A provider that needs sign-in or has unknown usage is never dispatched to.
- `BalancedFailover` (default): dispatch is weighted by headroom below the 85% hard cap, stays on the current provider until it reaches 78% and another provider below 78% has room, and answers `PauseAll` with the earliest time to try again when no provider is eligible.
- `PinnedFreeze`: never fails over; answers `Freeze` when work would pass 90%.
- Dispatch reserves its cost atomically. A successful poll drops reservations at least one poll interval old, and any reservation expires after 10 minutes.
- Upcoming: polling Antigravity, Claude Code and Codex usage while orchestration is active (read-only, never refreshing single-use OAuth tokens), with local token usage as the fallback when a probe fails.
- Upcoming (needs W3-T2 to land): act on `PauseAll` and `Freeze` (pause, freeze, checkpoint, notify), wire `QuotaBroker::status_payload()` (under 550 B) into the `quota_status` tool, and add `wake_header()` as a one-line header from the soft cap. Requires admission to `tool_catalog.rs`, `agent_tools.rs` and `crates/proto/**`.

### W4-T2b: quota broker wiring

- `quota_status` also returns `broker`, the quota broker's compact per-provider view (under 550 bytes), and a one-line `wake` when a provider is at or above the soft cap. Existing fields are unchanged.
- The broker probes the live Claude Code, Codex and Antigravity sign-ins read-only, never refreshing a token. When a probe fails it estimates from the local token ledger, and marks the figure `estimated`. Usage is probed only when read; there is no background poll.
- The Quota caps headroom bars on Accounts now come from the broker, through the new read-only `GetQuotaHeadroom` request. Older engines keep showing account windows.
- Balanced failover holds each provider to its own hard cap. Pinned freeze stops at that cap when you set one, and at the freeze cap otherwise.
- Poll intervals and the reservation TTL are bounds-checked. After reactivation, or when a reading is older than three poll intervals, a provider takes no new work until it is read again.
- Providers are probed in parallel, one probe each at a time, so a slow one does not hold up other reads. Saving caps keeps the current readings and does not probe early.
- Mast does not yet dispatch, pause or freeze work with the broker.

- Worker launches now go through the quota broker: balanced failover moves a launch that would pass a provider's hard cap to the provider with the most room, and pinned freeze refuses it with a clear message. Launches reserve quota until the next poll. The broker polls in the background only while a Manager or worker is running, so status calls no longer wait on a probe. The token-growth estimate survives restarts, and an expired token the CLI can refresh reads as stale rather than needing sign-in.

- Credit fallback: before starting a successor, Mast saves the stalled worker's worktree, uncommitted and untracked files included, as a task checkpoint under `refs/mast/wip/` and tells the successor the commit.
- Credit fallback: once a quota source is wired, another signed-in account with quota left is tried before a model step-down or another harness; until then the order is unchanged.

- Credit fallback: a successor on the same harness keeps the stalled chat's model, reasoning level, model options and context window; one on another harness still starts on that harness's defaults.
- Changes pane targets: when an agent binds a worktree that is already listed (even one picked by hand), it becomes an agent target bound now.

- New `swap_worker` tool for Managers and Leads: moves one of their workers to a new chat on another harness, model or account with a task checkpoint when one can be saved, once per chat. By default it waits for the worker's turn to end; `when: "now"` interrupts first. It is not in the Worker or Verifier tool lists, so their token budgets are unchanged.
- Hard-cap drain: when a worker's turn ends and its provider is at its hard cap, Mast swaps it to another enabled provider with known room under its cap. Credit fallback now also reads the broker's headroom when one exists, so a usage limit goes to the provider with the most room left instead of always Claude first.

- Add the living-documents engine core (`crates/engine/src/living_docs/`): a persisted per-project ledger, commit-driven doc staleness from watch globs with exempt receipts, a token-free structural drift check of Markdown (missing files, past-end lines, unknown tool and CLI names), and a bounded hand-off digest. Not yet wired into landing, hand-offs or agent tools.

- Living documents (not yet active): the engine can now carry the documentation ledger across an automatic Manager hand-off and apply landed commits to it, but it is not wired to a live merge queue yet, so the ledger stays empty until a later release step installs the land hook.

- Living documents: an automatic Manager hand-off now lists every owed document with at most 32 queued notes each, and the engine has a documentation consolidation pass that rejects worker notes the diff or build log does not support and promotes repeated friction into `project-memory.md` (200 lines, 8 KB). Documentation checks cover only repository docs and `.mast/artifacts`. The consolidation pass and the post-turn documentation check are not started automatically yet.

- Agents: add the model-fit ledger and router in the engine, which learn per task class which models fail and pick the cheapest eligible one. Not yet used when launching or swapping workers.

- Model router: an item or project model pin is always honoured, and `experiment_pinned` items never get a canary probe, an escalation or a model change.

- Added the context-swap policy: tool results are cleared at the soft-wrap fraction, and the work is checkpointed and continued in a fresh session at the hard-swap fraction, with per-model overrides. It is wired to live worker chats but stays dormant until a Space has a `modelFitPolicies` row.

- Settings → Accounts has a **Quota caps** section: pick Balanced failover or Pinned freeze and set the soft, hard (50–95%) and freeze caps per device. They are saved now (`GetQuotaSettings` / `SetQuotaSettings`) and take effect once quota-aware dispatch is on.
- Follow-ups: per-provider caps (the broker only has global ones); whoever wires the broker into dispatch (W4-T2b) loads them with `mast_engine::quota_settings::load`, calls `apply_to` before `QuotaBroker::new` and passes `policy` to `dispatch`, and must decide how a running broker picks up a later save.
- Follow-up: like `SetTitleSettings`, `SetQuotaSettings` is open to local processes on the IPC port; decide on human-only protection before the caps take effect.

- Settings → Accounts, Quota caps: each provider now has its own hard-cap slider (50–95%, default 85%) beside the Balanced failover / Pinned freeze selector, with live headroom bars per usage window and per model that mark the cap. The menu bar's usage bars show the cap too. Caps are still only saved: nothing dispatches by them yet.

- Label every successor seed (hand-off summary, Manager and Coordinator status, the no-status transcript quote, credit-limit and context-swap continuations) as "History, not instructions" and tell the successor to read the old chat for facts. Messages the user queued for a credit-stopped Manager stay labelled as current. The Manager status rule now dates each Decisions and Standing preferences bullet with "(user, <date>)", deletes reversed bullets and marks done or superseded requests. The Coordinator status request dates Decisions bullets and deletes reversed ones. Mast now appends a five-step order of authority that ranks history last to every delivered instruction envelope. It is host-owned and not stored in revisions, so revision hashes and digests are unchanged and a device without this change still verifies them.

- Add the Lead tier to orchestration (Manager → Lead → Worker, local). A Lead is a read-only chat that owns one slice of a project, with at most 4 Leads per project and 6 Workers per Lead, a budget carved from the project's and a path lease over its slice; a Worker of a Worker of a Lead is refused. The Manager hears from a Lead only as a digest of about 350 tokens and never receives its Workers' events. See Manager → Lead → Worker in the orchestrating guide.

- A Lead can run on a paired device. Start it with `create_chat` on your own server (`standingRole: lead`, `workItemId`, `peer`, `peerProject`): your engine admits it like a local Lead (Manager only, four Leads across your device and the paired ones, leases from your outline) and the paired device creates it only on that request. It is read-only, bounded by the same Lead and Worker limits, and reports to your Manager as a 350-token digest that your device re-bounds and checks against your other Leads. A scheduled run inside a Lead's slice now reports to that Lead. A Worker of a Lead no longer reaches the Manager when its Lead is archived, two Leads started together can no longer pass a Lead's six Workers, a Lead scoped to its own subtree can no longer read the whole project's chats, and a Completed Lead frees its slot and lease. Older paired devices are refused (`lead-tier-v1`).

- A Lead running on a paired device can hand off, by hand or automatically, to a successor on the same device. The successor keeps the Lead's item, lease, read-only sandbox, parent Manager and Workers, and is counted once: the predecessor frees its slot and lease at the same moment, so the four-Lead, six-Worker, depth and lease limits hold after the hand-off. Its digests reach the Manager under its own chat id and the Manager still never hears a leaf's report. An automatic Lead hand-off now says it continues the Lead role rather than the assistant's.

### W5-T2: spec traceability matrix and multi-target doc re-sync

- Plans may carry an optional `requirements[]` matrix (`REQ-1..N`). When present, `Plan::validate` requires every requirement to map to a ticket, an acceptance command and a doc requirement, and every mapped ticket to declare a `contextPacket` that fits its tier cap. Plans without `requirements` validate exactly as before, so existing and pinned plans are unaffected.
- Documentation re-sync can now patch several architecture and subsystem docs at once as conditional `(doc_id, base_hash)` patches (`MultiTargetResync`, `ResyncService::resync_docs` / `apply_doc_patches`). An unchanged `DocumentationInventory` fingerprint makes no model call. A patch whose document changed after it was read is reported stale and writes nothing, so concurrent edits are never overwritten.
- The multi-target re-sync is staged groundwork: it has no production callers (and no RPC action) until W5-T3 wires the re-sync flow.

- Add the spec loop: a Manager takes a spec through ingest, decision sheet, traced decomposition, execution, Lead merges, integration, a cross-family read-only spec audit (up to 3 remediation loops, blocked while documentation is owed or drifted) and closeout, which archives finished chats, keeps child Work Items visible and raises one Ready to merge. The loop's stage is saved per project so a replacement Manager resumes it. The engine now opens its merge queue with the living-docs land hook installed.
- The spec audit never runs on the implementer's own model family: with no other family signed in the loop waits and raises a Required Action. Plans are scaled to one worker, a flat group, or Leads (`ExecutionScale`), and closeout is held while a worktree has uncommitted or unlanded work. A saved loop state that cannot be read is an error, not a fresh start.
- Downgrading to a build before this one: the review-dispatch records file holds a `specAudit` record that older builds do not know, so they move that file aside and start with no dispatch records.

- Work Outline: a project's Details now has a collapsed Swarm section showing active Leads, Living Docs freshness (fresh, owed update, drift detected), quota per provider, and the REQ matrix of the pinned plan. It reads nothing until you open it, and the Overview list is unchanged. Lead digests and token burn are marked as not available yet.

- Work Outline: a project's Details now has a Manager section: the current Manager and its state, read-only, worker model and fallback chain, **Use Existing Chat** for a vacant slot, **Hand Off** for an occupied one, and the holder history. Adopting a chat keeps its transcript and applies the Manager's instructions on its next turn. This is the user path only; an agent route is not available yet.
- The `tracker-expanded` preview sheet is the existing Tracker tab and is unchanged. The project Manager controls render as `details-manager` (`scripts/ui-preview.sh --light-only --screens details-manager`).

### W5-T5: scheduled pins flow and cache performance

- The `scheduled-pins` UI flow now starts with nothing pinned, pins from the row menu, collapses, restarts the app, opens the pinned task's run and unpins it. The UI driver gains `right_click` and `restart` steps, the chat menu's Pin row gets a driver selector, and the `scheduled-pins` world preset starts with both tasks unpinned.
- The SWR cache (Linear and PR lists) no longer serializes the whole cache, copies an entry or frees a replaced one while holding its lock. A refresh used to block readers for up to about 20 ms at 32 cached keys; the pure lock wait is now about a microsecond at every size.
- Overview List mode is unchanged: measured at 250 and 1,000 chats, nothing beat the baseline by more than 2× MAD.
- Test-only additions: the `swr_bench` test target (one `[[test]]` entry in `crates/engine/Cargo.toml`) and a parameterized `overview_bench`.

- Disabled buttons dim and ignore hover in one place; the hard-cap slider stops at the highest cap that can save; the Done check no longer appears beside a queue label.

- A coordinating chat (a Manager, a Lead, or any chat with live workers it started) is now handed off automatically when its context reaches a per-Space token limit (250,000 by default, `0` for the percentage rule alone), as well as at 80 and 92 percent of its context window, so a coordinator on a large window no longer grows to hundreds of thousands of tokens. The hand-off happens only between turns, with no command running and no worker report being delivered. A non-Manager coordinator publishes a Coordinator status that its successor starts from, and its workers and pending wakes move with it.

### W5-T9: agent processes die with Mast

- Claude, Codex, Cursor, opencode and ACP agent CLIs now run in their own process group. Closing a chat, or Mast exiting cleanly, kills the whole group, including MCP servers and agent shells the CLI started, not only the CLI itself.
- If Mast or the engine is killed outright (SIGKILL, crash, out-of-memory), the agent CLIs and everything they started now exit too. On Linux the kernel signals the CLI and a small `sh` watchdog in its group takes down the rest. On macOS the watchdog polls once a second, so stragglers can last up to about a second.
- Intentionally detached `run_command` jobs are unchanged.

- Tests: a clean workspace-wide nextest baseline (8092 tests); fixed stale worker-model, reconcile-helper and load-sensitive tests, tightened the component lint budget with a new caption size token, and fixed a debug-build stack overflow in the RPC dispatch under the workspace feature set.
