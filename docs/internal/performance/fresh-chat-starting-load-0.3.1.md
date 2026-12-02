# Fresh-Chat Starting-Load Investigation (v0.3.1 · W9 / INV-3)

- **Date:** 2026-12-01
- **Base commit inspected:** `origin/v0.3.1` @ `6e265f59ef83be46835760bc49f8d9b567602a1b` (read-only; no code changes, no Cargo)
- **Measurement host:** `fedora` (laptop, Linux); comparison snapshot from `fedora-desktop`
- **Claude Code CLI version:** `2.1.329 (Claude Code)` (`<home>/.local/bin/claude`)
- **Model:** `claude-sonnet-5-5` (default alias/model on this install)
- **Measurement command:** `claude -p "Reply with OK." --output-format json --no-session-persistence`, with `tokens = input_tokens + cache_creation_input_tokens + cache_read_input_tokens`. Introspection runs used `--output-format stream-json --verbose` (verified 0-token overhead: `19,855 == 19,855`).
- **Stability:** Repeated runs across identical configurations were deterministic to the single token (`0%` variance across 2–4 repeats on key rows: `19,855`, `18,901`, `20,709`, `21,002`).
- **Working directories:** `/tmp/inv3-scratch` (clean directory outside git; `~/Work/claude/scratch` does not exist on this host) and `<home>/Work/mast` (real `mast` repo with `.claude/skills/mast-ui-render/SKILL.md` and `~/.claude/projects/<project-key>/memory/MEMORY.md`, 22 lines / 3,317 bytes).

---

## 1. Executive Summary & Lever Gate Table

Live fresh autonomous `ClaudeCode` Sonnet workers on this Fedora laptop currently start at **25,102–28,920 tokens** (median **~27.1k** in `token-usage.sqlite3`; `23,882–25,923` on `fedora-desktop`). The W9 plan separately reports a 49–56k MacBook baseline. The host and launch configurations differ, so that comparison cannot isolate any one lever.

L1 alone clears the **≥ 3k local Claude startup gate**, saving **7,686 tokens** in the 200K launch simulation. L2–L6 fall below the gate in that mode. The Manager is seeking David’s decisions on possible L3 and L6 exceptions. L6 remains open as a tool-reach correctness issue.

The combined fixture runs measured **10,770–10,844 tokens** with L1 + L3 + L6, and **8,432** with L4 added. Section 4 projects live loads from those runs. The measured laptop median is already below the 30k target.

| Lever | Mechanism | Standalone Delta (1M, this host) | Delta in 200K Worker Mode (`DISABLE_1M=1`) | Marginal Delta After L1 | ≥ 3k Gate (this host) | Recommendation |
|---|---|---:|---:|---:|---|---|
| **L1** | `--tools Bash,Read,Edit,Write,Grep,Glob,ToolSearch` | **-11,311** (no-MCP) / **-10,730** (mast+MCP) *(measured)* | **-7,686** (`-5,772` with `+Agent`) *(measured)* | — | **PASS (2.5–3.8×)** | **Build.** Always include `ToolSearch`; omit `Skill` (+6,225 tok). |
| **L2** | `--setting-sources project,local` | **-2,948** net (`-3,158` synced skills, **+210** lost `attribution`) *(measured)* | **~0** *(measured; 200K already caps skill list)* | **0** (**+210 regression** unless `attribution` re-injected) *(measured)* | **Below gate** | Preserve explicit attribution settings if revisited. The reviewer depends on user settings. |
| **L3** | `--strict-mcp-config` (Mast config only) | **-954** (`mast-desktop` only) *(measured)* | **-918** *(measured)* | **-918** *(measured)* | **Below gate** | Savings do not justify implementation. Manager is seeking an exception decision. |
| **L4** | `--settings '{"autoMemoryEnabled":false}'` *(NOT `autoMemoryDirectory: null`)* | **-2,338** (`1,552` `MEMORY.md` + `786` prompt) *(measured)* | **-2,412** *(measured)* | **-2,338 to -2,412** *(measured)* | **Below gate** | Use `autoMemoryEnabled: false` if the W10 `memory_index` option is pursued. |
| **L5** | Drop `mast-peer-*` / dedup 1,895-char `INSTRUCTIONS` | **-960** drop peer (`-665` instr dedup, `-295` 13 tool names) *(measured)* | **-918** live `mast-desktop` *(measured)* | **0** if L3 drops peer (`-665` if peer allowlisted) *(measured)* | **Below gate** | Peer removal overlaps with L3. |
| **L6** | Resolve autonomous workers to `Worker` (27 tools, Compact, 866-char prompt) | **-1,310** startup + **-730** per 3 deferred tools loaded *(historical mock)* | **-1,310** startup + **-730** per 3 loaded *(historical mock)* | **-1,310** startup + ~243/loaded tool *(historical mock)* | **Below gate** | Keep the catalog gap open for tool-reach correctness. Manager is seeking an exception decision. |

---

## 2. Fresh-Worker Baseline & Ingredient Build-Up

### 2.1 Live Autonomous Workers in `token-usage.sqlite3` (Measured)

Earliest `context_samples` (`role = 'main'`, top-level, `harness = 'ClaudeCode'`, `sessionStart = 'fresh'`):

| Host | Sample | Model | Starting Load Range | Median | Notes |
|---|---|---|---:|---:|---|
| `fedora` (laptop) | 16 recent fresh autonomous workers (2026-12-01) | `claude-sonnet-5-5` | 25,102 – 28,920 | ~27,138 | Includes `mast-agent` (broad catalog) + `mast-desktop` (13) + `MEMORY.md` + Work Outline envelope + initial prompt |
| `fedora` (laptop) | 4 recent fresh orchestrators (2026-12-01) | `claude-opus-5-5` | 27,480 – 32,887 | ~29,165 | Same host config, larger coordinator prompt |
| `fedora` (laptop) | Title generator | `claude-haiku-4-5` | 808 | 808 | Lean flags: `--tools "" --strict-mcp-config --setting-sources ""` |
| `fedora-desktop` | 2 recent fresh workers (2026-11-28) | `claude-sonnet-5-5` | 23,882 – 25,923 | ~24,903 | `~/.claude.json` has `mcpServers: []` |

### 2.2 Ingredient Build-Up (`claude -p "Reply with OK." --output-format json --no-session-persistence`)

All rows are **measured** on `fedora` with `claude-sonnet-5-5`, Claude Code `2.1.329`.

| Row | Configuration | Cwd | Total Tokens | Delta vs Prev | Breakdown (`in` / `cc` / `cr`) | Notes |
|---|---|---|---:|---:|---|---|
| **A1** | `--tools "" --setting-sources "" --strict-mcp-config --mcp-config '{"mcpServers":{}}'` | `/tmp/inv3-scratch` | **2,963** | — | 2 / 2,312 / 649 | Pure Claude Code default system prompt floor |
| **A2** | `--tools "" --strict-mcp-config --mcp-config '{"mcpServers":{}}'` (user settings on) | `/tmp/inv3-scratch` | **2,963** | +0 | 2 / 0 / 2,961 | User synced skills do not load without `Skill` tool |
| **A3** | `--tools default --setting-sources "" --strict-mcp-config --mcp-config '{"mcpServers":{}}'` | `/tmp/inv3-scratch` | **15,953** | +12,990 | 2 / 4,540 / 11,411 | 23 default built-in tools + 17 built-in skills |
| **A4** | `--tools default --strict-mcp-config --mcp-config '{"mcpServers":{}}'` (user settings on) | `/tmp/inv3-scratch` | **18,901** | +2,948 | 2 / 7,226 / 11,673 | +3,158 (13 synced `anthropic-skills:*` skills) − 210 (`attribution: ""` in `~/.claude/settings.json`) |
| **A5** | Default CLI (`--tools default`, user settings + `~/.claude.json` `mast-desktop`) | `/tmp/inv3-scratch` | **19,855** | +954 | 2 / 0 / 19,853 | Adds `mast-desktop` (13 deferred tools + 1,895-char `INSTRUCTIONS`) |
| **A6** | Default CLI in `mast` repo (+ `.claude/skills/mast-ui-render` + 3.3 KB `MEMORY.md`) | `<home>/Work/mast` | **21,663** | +1,808 | 2 / 0 / 21,661 | Adds project skill (+34), `MEMORY.md` (+1,552), repo git/env context (+222) |
| **A7** | `A6` + `CLAUDE_CODE_DISABLE_1M_CONTEXT=1` (Mast's 200K worker env) | `<home>/Work/mast` | **18,619** | **-3,044** | 2 / 5,168 / 13,449 | Claude Code shrinks its skill-listing budget proportionally for 200K vs 1M |
| **C0 (1M)** | `A6` + `mast-agent` (77-definition fixture, Full, 1,895-char `INSTRUCTIONS`) | `<home>/Work/mast` | **23,728** | +2,065 | — | Realistic pre-envelope worker baseline (1M) |
| **C0 (200K)** | `A7` + `mast-agent` (77-definition fixture, Full, 1,895-char `INSTRUCTIONS`) | `<home>/Work/mast` | **20,758** | +2,139 | — | Realistic pre-envelope Mast 200K worker baseline |

*Why the 200K drop (`A6 → A7`, `-3,044`) matters:* `crates/harness/src/claude/mod.rs:343` already sets `CLAUDE_CODE_DISABLE_1M_CONTEXT=1` for 200K workers (`A6-nomcp = 20,709` vs `A7-nomcp = 17,665`, identical `cr = 13,449` and `-3,044` in the dynamic suffix). Because 200K mode already caps the 31-skill listing, L1's savings on `Skill` are ~3k smaller in 200K (`-7,686`) than in 1M (`-10,730`), though still well above the 3k threshold.

---

## 3. Detailed Lever Measurements (L1–L6)

### L1 · `--tools` Core Set & MCP Reachability via `ToolSearch`

Measured in `/tmp/inv3-scratch` with `--strict-mcp-config --mcp-config '{"mcpServers":{}}'` (default user settings), against the all-built-ins baseline (`A4 = 18,901`, 23 default built-in tools in `2.1.329`):

| `--tools` Value | Loaded Built-ins (`system/init`) | Total Tokens | Delta vs `default` (18,901) | Incremental vs `core6` (7,590) |
|---|---|---:|---:|---:|
| `default` | 23 (`Task, Bash, Cron*, DesignSync, Edit, Enter/ExitWorktree, ListAgents, Monitor, NotebookEdit, PushNotification, Read, RemoteTrigger, ReportFindings, ScheduleWakeup, SendMessage, Skill, TaskStop, ToolSearch, WebSearch, Write`) | **18,901** | 0 | +11,311 |
| `""` (none) | 0 | **2,963** | -15,938 | -4,627 |
| `Bash,Read,Edit,Write,Grep,Glob` (`core6`) | 6 (`Bash, Edit, Glob, Grep, Read, Write`) | **7,590** | **-11,311** | 0 |
| `core6,Agent` | 7 (`Task` + `core6`) | **9,504** | -9,397 | **+1,914** |
| `core6,Task` | 7 (`Task` + `core6`) | **9,504** | -9,397 | **+1,914** |
| `core6,ToolSearch` *(no MCP)* | 7 (`ToolSearch` + `core6`) | **7,590** | **-11,311** | **+0** |
| `core6,Skill` | 7 (`Skill` + `core6`) | **13,815** | -5,086 | **+6,225** |
| `core6,TodoWrite` | 6 (`core6`; `TodoWrite` ignored) | **7,590** | -11,311 | **+0** |
| `core6,Agent,ToolSearch,Skill,TodoWrite` | 9 (`Task, Skill, ToolSearch` + `core6`) | **15,729** | -3,172 | **+8,139** *(exact sum: 1,914+0+6,225+0)* |

**Key L1 findings:**
1. **`Skill` is the heavy tool (+6,225 tokens alone).** Enabling `Skill` injects all 30 built-in + synced skill descriptions into the prompt. `Agent` (which aliases to `Task` in `2.1.329`) costs `+1,914`, `TodoWrite` is a no-op (`+0`), and `ToolSearch` costs `+0` when no deferred MCP tools are attached.
2. **MCP reachability under restricted `--tools` (VERIFIED PASS):** With `mast-desktop` (13 MCP tools) attached and `--tools Bash,Read,Edit,Write,Grep,Glob,ToolSearch` (no MCP tool named in `--tools`):
   - `system/init` still listed all 13 `mcp__mast-desktop__*` tools.
   - Live functional probe: Claude called `ToolSearch(query="select:mcp__mast-desktop__list_devices")`, loaded the tool, called `mcp__mast-desktop__list_devices({})`, and returned the live device count (`1`). MCP tools do **not** need listing in `--tools`.
3. **CRITICAL: Omitting `ToolSearch` disables MCP deferral and causes an eager-loading regression!**
   - `core6` (no `ToolSearch`) + `mast-desktop` (13 tools): **12,040** (`+4,450` over `7,590`). Claude called `mcp__mast-desktop__list_devices` directly in 1 step because all 13 MCP schemas were eagerly loaded!
   - `core6,ToolSearch` + `mast-desktop` (13 tools): **9,159** (`+1,569` over `7,590`, i.e., **-2,881 tokens saved** by keeping `ToolSearch`, whose own overhead with deferred tools is only ~615 tokens). With 27–75 live `mast-agent` tools, omitting `ToolSearch` would eagerly load ~3k–16k tokens of schemas. **`ToolSearch` must always be included in `--tools` whenever MCP servers are attached.**

---

### L2 · `--setting-sources project,local` & `--settings` Merge

Measured with `--strict-mcp-config --mcp-config '{"mcpServers":{}}'` (1M context):

| Row | Cwd | Flags | Total Tokens | Delta vs Default | Skills (`init`) | Memory (`init`) |
|---|---|---|---:|---:|---:|---|
| **L2-s0** | `/tmp/inv3-scratch` | default (`user,project,local`) | **18,901** | 0 | 30 | `…/-tmp-inv3-scratch/memory/` |
| **L2-s1** | `/tmp/inv3-scratch` | `--setting-sources project,local` | **15,953** | **-2,948** | 17 | `…/-tmp-inv3-scratch/memory/` |
| **L2-s2** | `/tmp/inv3-scratch` | `--setting-sources ""` | **15,953** | -2,948 | 17 | `…/-tmp-inv3-scratch/memory/` |
| **L2-m0** | `<home>/Work/mast` | default (`user,project,local`) | **20,709** | 0 | 31 | `…/<project-key>/memory/` |
| **L2-m1** | `<home>/Work/mast` | `--setting-sources project,local` | **17,761** | **-2,948** | 18 | `…/<project-key>/memory/` |
| **L2-m2** | `<home>/Work/mast` | `--setting-sources project,local --settings '{"attribution":{"commit":"","pr":""}}'` | **17,551** | **-3,158** | 18 | `…/<project-key>/memory/` |
| **L2-m3** | `<home>/Work/mast` | `--setting-sources ""` | **17,727** | -2,982 | 17 | `…/<project-key>/memory/` |
| **L2-L1a** | `<home>/Work/mast` | `--tools core6,ToolSearch` (default sources) | **9,364** | 0 | 31 | `…/<project-key>/memory/` |
| **L2-L1b** | `<home>/Work/mast` | `--tools core6,ToolSearch --setting-sources project,local` | **9,574** | **+210** | 18 | `…/<project-key>/memory/` |
| **L2-L1c** | `<home>/Work/mast` | `--tools core6,ToolSearch --setting-sources project,local --settings '{"attribution":{"commit":"","pr":""}}'` | **9,364** | **0** | 18 | `…/<project-key>/memory/` |

**Loss inventory on this install (`fedora`):**
- **Dropped:**
  1. **13 synced `anthropic-skills:*` user skills** (`~/.claude/skills/synced/*`: `built-in-browser`, `chrome-browser`, `computer-use`, `deep-research`, `docs`, `docx`, `google-workspace`, `import-memory`, `morning`, `pdf`, `pptx`, `skill-creator`, `xlsx`) — **3,158 tokens** (when `Skill` is enabled in 1M mode).
  2. **`~/.claude/settings.json`** (`{"theme": "auto", "attribution": {"commit": "", "pr": ""}}`). Dropping `attribution` causes Claude Code to **re-inject its default git commit/PR co-author attribution prompt (+210 tokens)**, directly violating Mast's no-agent-attribution commit rule unless Mast re-passes `attribution` via `--settings`!
  3. On a MacBook, excluding user sources would also drop any user-installed plugins, hooks and custom agents. The ~9k L2 projection assumes those sources add ~9k net prompt tokens and that the relevant skill and plugin content is still injected under the tested tool set and window. No MacBook L2 run was measured.
- **Kept:**
  - All 17 built-in Claude Code skills + 1 project skill (`mast-ui-render`, 34 tokens: `17,761 - 17,727`).
  - All 4 built-in plugins (`cc-plugin-agents-md`, `cc-plugin-telemetry`, `cc-plugin-privacy`, `cc-plugin-plugin-authoring`) and all 6 built-in agents (`claude`, `Explore`, `general-purpose`, `Plan`, `statusline-setup`, `web-fetch`).
  - **The auto-memory index (`MEMORY.md`) is NOT dropped by L2** (`memory_paths.auto` remains active).
- **`--settings` merge check (VERIFIED PASS):** A `UserPromptSubmit` command hook passed via `--settings` **fired cleanly under both `--setting-sources project,local` and `--setting-sources ""`**, confirming Mast's `--settings` JSON (including `fastMode`, `alwaysThinkingEnabled`, `ultracode`, and W2/W4 hook blocks) still applies when user settings are excluded.
- **Interaction with L1:** Once L1 omits `Skill`, L2 saves **0 tokens** on this install (`9,364 → 9,364` with `attribution` preserved, or `+210` regression without it).

---

### L3 · `--strict-mcp-config` & 30-Day Connector Usage Audit

**Configured external MCP servers on this install (`claude mcp list` & `~/.claude.json`):**
- User `~/.claude.json`: `mast-desktop` (`<home>/.local/bin/mast mcp --peer desktop`, 13 read-only tools). Connected in `-p` headless runs.
- Four cloud connectors appeared in `claude mcp list`. None attached during the sampled headless runs. Only the user-configured peer appeared in `system/init.mcp_servers`.
- `fedora-desktop`: `~/.claude.json` has `mcpServers: []` (0 user servers).

**Token measurement (`/tmp/inv3-scratch`, all built-ins):**
- Default (`mast-desktop` connected): **19,855**
- `--strict-mcp-config --mcp-config '{"mcpServers":{}}'`: **18,901** (**-954 tokens**)
- In `<home>/Work/mast` with the 77-definition `mast-agent` fixture + `core6,ToolSearch`: `12,998 → 12,080` (**-918 tokens** in 1M; `13,072 → 12,154`, **-918 tokens** in 200K).

**30-day usage audit (`token-usage.sqlite3` `diagnostics` + all 436 Claude Code JSONL transcripts under `~/.claude/projects/*`, plus desktop `token-usage.sqlite3`):**

| Server group | Laptop diagnostics (30d) | Laptop transcripts (30d) | Desktop diagnostics (30d) | Child usage |
|---|---:|---:|---:|---|
| Mast agent server | 6,407 calls (383 chats) | 8,023 calls (351 sessions) | 517 calls (67 chats) | Kept by Mast’s MCP config |
| User-configured peer server | 86 calls (11 chats) | 108 calls (7 sessions) | 0 | 36 calls across 9 worker chats |
| SaaS connectors (combined) | 1 call (1 chat) | 1 call (1 session) | 1 call (1 chat) | At most one recorded call per source |

**L3 conclusion:** The measured **918–954 tokens** on the laptop and the absence of a user MCP server in the desktop snapshot put L3 below the local gate. An allowlist can cover peer reach where needed. The **6–8k MacBook projection** assumes user-configured connectors attach to headless Claude and contribute that much combined schema and instruction text. This investigation measured no MacBook runs.

---

### L4 · Auto-Memory Index (`MEMORY.md`)

Measured in `<home>/Work/mast` (which has `~/.claude/projects/<project-key>/memory/MEMORY.md`, 22 lines / 3,317 bytes) with `--strict-mcp-config --mcp-config '{"mcpServers":{}}'`:

| Row | Flags | Total Tokens | Delta vs Base | Skills (`init`) | `memory_paths` (`init`) |
|---|---|---:|---:|---:|---|
| **L4-0** | default (`MEMORY.md` loaded) | **20,709** | 0 | 31 | `{'auto': '…/<project-key>/memory/'}` |
| **L4-1** | `--settings '{"autoMemoryDirectory":null}'` | **17,551** | -3,158 *(spurious!)* | **18** | `{'auto': '…/<project-key>/memory/'}` **(STILL LOADED!)** |
| **L4-2** | `--settings '{"autoMemoryDirectory":"<empty_tmp_dir>"}'` | **19,157** | **-1,552** | 31 | `{'auto': '/tmp/inv3-emptymem-.../'}` |
| **L4-3** | `--settings '{"autoMemoryEnabled":false}'` | **18,371** | **-2,338** | 31 | `{}` **(CLEANLY DISABLED)** |
| **L4-4** | `--setting-sources project,local` (L2 alone) | **17,761** | -2,948 | 18 | `{'auto': '…/<project-key>/memory/'}` |
| **L4-5** | L2 + `--settings '{"autoMemoryDirectory":null}'` | **17,761** | **0 vs L2** | 18 | `{'auto': '…/<project-key>/memory/'}` **(CONFIRMS NO-OP ON MEMORY)** |
| **L4-6** | L2 + `--settings '{"autoMemoryEnabled":false}'` | **15,423** | **-2,338 vs L2** (-5,286 total) | 18 | `{}` |

**CRITICAL FINDING ON L4:**
1. **L2 does NOT disable auto-memory** (`L4-4` keeps `memory_paths.auto` intact; `L4-6` saves the exact same `-2,338` on top of L2).
2. **The plan's proposed `autoMemoryDirectory: null` is BROKEN on Claude Code `2.1.329`.** It leaves `memory_paths.auto` pointed at the project's `MEMORY.md` (`L4-5 == L4-4 == 17,761`) while triggering a side effect that drops synced user skills when `user` sources are on (`L4-1` dropped skills 31 → 18 while keeping `MEMORY.md` loaded!).
3. **The working override is `"autoMemoryEnabled": false`**, which removes both the `MEMORY.md` contents (`1,552` tokens) and the auto-memory system prompt section (`786` tokens) for **`-2,338` tokens** total (vs `-1,552` for an empty `autoMemoryDirectory`).
4. With the measured 3.3 KB `MEMORY.md`, `-2,338` tokens is below the `≥ 3k` standalone gate (and `-2,412` in 200K after L1+L3+L6). A ~4.5–5 KB index could clear 3k if token density and fixed prompt overhead match this fixture. That is a projection.

---

### L5 · Peer Server (`mast-peer-*` / `mast-desktop`) & Duplicated Instruction Block

**Code inspection (`origin/v0.3.1` @ `6e265f59ef83`):**
- Mast's `AgentToolsLaunch::injection` (`crates/engine/src/agent_tools.rs:609-632`) injects **only `mast-agent`** into `--mcp-config`. Mast never attaches a `mast-peer-*` server itself; peer servers such as `mast-desktop` (`mast mcp --peer desktop`) come from the user's `~/.claude.json`.
- Probing `<home>/.local/bin/mast mcp --peer desktop` directly confirmed:
  - `initialize.instructions` emits the full **`INSTRUCTIONS` block (1,895 chars)** verbatim (`crates/mcp/src/jsonrpc.rs:207`, because `catalog_role()` returns `None` for a direct peer).
  - `tools/list` returns **13 read-only tools** (10,111 JSON bytes).

**Token measurement (`/tmp/inv3-scratch`, all built-ins, mock `mast-agent` with 77 raw definitions + peer 13 tools):**

| Row | MCP Servers Attached | Total Tokens | Delta vs `L5-2` |
|---|---|---:|---:|
| **L5-1** | `mast-agent` (77-definition fixture) alone (`--strict-mcp-config`) | **21,002** | **-960** |
| **L5-2** | `mast-agent` (77-definition fixture) + `mast-peer-desktop` (13 tools, 1,895-char `INSTRUCTIONS`) | **21,962** | 0 |
| **L5-3** | `mast-agent` (77-definition fixture) + `mast-peer-desktop` (13 tools, 48-char 1-line pointer `"Same read-only tools as mast-agent, on desktop."`) | **21,297** | **-665** |
| **L5-4** | `mast-agent` (77-definition fixture) + LIVE `mast-desktop` from `~/.claude.json` (no `--strict`) | **21,920** | -42 *(shorter server name)* |

**L5 conclusion:** Dropping the peer server saves **918–960 tokens** (**-665** from deduplicating the 1,895-char `INSTRUCTIONS` block + **-295** for the 13 deferred tool names) — below the `≥ 3k` gate. Moreover, **L3 (`--strict-mcp-config`) would remove `~/.claude.json`'s `mast-desktop` from autonomous chats** with zero additional peer-detachment code. The one-line pointer measured 665 tokens of savings in the peer fixture.

---

### L6 · Live Worker Catalog (75 vs 27) & `ToolCatalogProfile::Compact`

#### Root Cause Confirmed (`origin/v0.3.1` @ `6e265f59ef83`)

The ingest summary's hypothesis is **CONFIRMED** as the exact root cause:

1. **Stored role IS `"worker"`:** When an orchestrator spawns a child chat via `create_chat` (without `standing_role: Lead` and without `launch_role: Reviewer|Verifier`), `model_defaults::launch_role` (`crates/engine/src/model_defaults.rs:95-115, 545-555`) stamps `LaunchRole::Worker` (`"worker"`).
2. **`narrowed_catalog_role(Some("worker"), None)` returns `None`:** In `crates/engine/src/agent_tools.rs:639-662` & `1635-1653`:
   - `catalog_role()` checks Admin / Personal Assistant / Manager / Lead / `peer_lead_item`, then for any chat with `context.chat_has_parent`:
     ```rust
     let spec = self.workspace.chat_task_spec(&context.grant.chat_id, &context.grant.space_id);
     let stored = self.workspace.chat_launch_role(&context.grant.chat_id);
     narrowed_catalog_role(stored.as_deref(), assigned_catalog_role(spec.as_ref()))
     ```
   - `assigned_catalog_role(spec)` returns `None` whenever `spec` is `None` or `spec.required_report == false`.
   - `narrowed_catalog_role(stored, assigned)` checks **only** `is_review_launch_role(stored)` (`Some("reviewer" | "verifier")`) and otherwise returns `assigned` — **ignoring `Some("worker")`** and returning **`None`**!
3. **Consequences of `catalog_role() == None`:**
   - `crates/mcp/src/jsonrpc.rs:207` sends full `INSTRUCTIONS` (**1,895 chars**) instead of `WORKER_ROLE_PROMPT` (**866 chars**).
   - `crates/mcp/src/jsonrpc.rs:221` applies `tool_visible`. At the inspected base, `crates/mcp/src/tools/tool_catalog.rs:1006–1016` excludes `quota_status` and `swap_worker` for `None`, leaving **75** of **77 raw definitions**. The intended Worker catalog has **27** tools. A resolved Verifier gets **18** tools in Compact and the generic **1,895-character** initialize instructions because `worker_catalog` matches only Worker (`jsonrpc.rs:207`, `tool_catalog.rs:998`).
   - `crates/mcp/src/jsonrpc.rs:222` checks `matches!(role, Some(Worker | Verifier))` → `false`, falling back to `profile_from_env()` = `Full` on Claude Code/Codex/Cursor (`configure_catalog` only sets `MAST_MCP_CATALOG=compact` for `HarnessId::Antigravity`).
   - **Important nuance (already half-fixed in `jsonrpc.rs:222`):** Once `catalog_role()` resolves to `Some(Worker)` or `Some(Verifier)`, `jsonrpc.rs:222-226` **already forces `ToolCatalogProfile::Compact` for all harnesses**, not just Antigravity! Only Lead/Manager/interactive chats still depend on `MAST_MCP_CATALOG`.
   - **Secondary consequence (`sessions.rs:641`):** `is_task_worker_chat()` also relies on `assigned_catalog_role(spec.as_ref())`, so `stamp_worker_flag` (worker env scrubbing P12) also evaluates `false` when an item lacks a `taskSpec`.

#### Live catalog and tool reach

The live `mast-agent` MCP registration for the review exposed **75 tools**. It included `context_read_slice` and excluded `quota_status` and `swap_worker`, matching the base code for `None`. A direct stdio capture used the installed `mast mcp` with the review run’s injected MCP environment. It sent these newline-delimited requests:

```json
{"jsonrpc":"2.0","id":1,"method":"initialize","params":{"protocolVersion":"2025-11-25","capabilities":{},"clientInfo":{"name":"inv3-review","version":"1"}}}
{"jsonrpc":"2.0","id":2,"method":"tools/list","params":{}}
```

That installed CLI reported version `0.3.0`, **1,895** initialize instruction characters and **74** tool names. Its list differed from the live connector by one entry, `context_read_slice`. The install’s exact source revision was unverified. The **75** count describes the inspected base and live connector, and the **77** count describes the historical fixture.

The seven-day telemetry sample recorded calls to **26 distinct tools** outside the 27-name Worker allowlist from parented worker chats. This establishes broader tool reach and includes coordination operations such as `create_chat`, `wait_for_turn` and `archive_chat`.

**L6 remains open for tool-reach correctness.** W9 scopes changes to chats with both `parentChatId` and `requiredReport: true`. Preserve Manager, Lead and sub-coordinator reach, and retain Reviewer and Verifier role handling. An unconditional fallback for every parented chat with stored role `worker` would also narrow children that coordinate other chats. Verify coordinator routing and the leaf tools required by worker prompts before changing catalog resolution.

#### Historical Mock Measurements for L6 (Startup & Deferred Tool Loads)

These token counts come from the historical mock run in `/tmp/inv3-scratch` with `--strict-mcp-config` and all built-ins. The mock used 77 raw definitions for the broad catalog, approximate schemas, and the Worker prompt for Verifier. The corrected 75-tool and Verifier cases have no token measurements. Live startup and deferred-load deltas are unverified.

| Row | `mast-agent` Mode | Tool Count | JSON Bytes | Startup Tokens (deferred) | Delta vs 77-definition fixture |
|---|---|---:|---:|---:|---:|
| **L6-0** | No MCP | 0 | 0 | **18,901** | -2,101 |
| **L6-1** | Full 77 + Full profile + 1,895-char `INSTRUCTIONS` | 77 | 63,820 | **21,002** | 0 |
| **L6-2** | Full 77 + Compact profile + 1,895-char `INSTRUCTIONS` | 77 | 51,501 | **21,002** | **0** *(deferred at startup)* |
| **L6-3** | Worker 27 + Full profile + 866-char `WORKER_ROLE_PROMPT` | 27 | 21,866 | **19,692** | **-1,310** |
| **L6-4** | Worker 27 + Compact profile + 866-char `WORKER_ROLE_PROMPT` | 27 | 12,512 | **19,692** | **-1,310** *(startup)* |
| **L6-5** | Verifier 18 + Compact profile + 866-char **mock** Worker prompt | 18 | 6,946 | **19,531** | **-1,471** *(startup)* |

**Deferred-load measurement (`ToolSearch` loading 3 common worker tools: `work_outline_read_current`, `artifact_publish`, `report_to_parent`, under `--tools core6,ToolSearch`):**
- `worker27_full`: Turn 1 = `9,080` → Turn 2 = `10,866` (**+1,786 tokens** added to context)
- `worker27_compact`: Turn 1 = `9,080` → Turn 2 = `10,136` (**+1,056 tokens** added to context)
- **Compact deferred-load savings:** **-730 tokens across 3 tools** (**~243 tokens/tool, -41%**) — re-read on every subsequent request of the chat! **Cross-harness projection:** If a harness eagerly sends the entire catalog on turn 1 and tokenizes it at about four bytes per token, the mock Full-to-Worker Compact difference of 51,308 JSON bytes implies ~12–13k tokens. Codex and Antigravity savings were unmeasured. Actual results depend on catalog filtering, schema serialization, tokenizer and deferral behavior.

---

## 4. Combined W9 Simulation (`<home>/Work/mast`)

Starting load for the historical launch simulation, measured in `<home>/Work/mast` (with `MEMORY.md`, `.claude/skills/mast-ui-render`, a mock `mast-agent` and live `mast-desktop`), comparing 1M default vs Mast's 200K worker launch (`CLAUDE_CODE_DISABLE_1M_CONTEXT=1`):

| Step | Configuration | 1M Default | Δ vs C0 (1M) | 200K Worker (`DISABLE_1M=1`) | Δ vs C0 (200K) |
|---|---|---:|---:|---:|---:|
| **C0** | Baseline (77-definition `mast-agent` fixture + `mast-desktop` + all built-ins + user settings + `MEMORY.md`) | **23,728** | 0 | **20,758** | 0 |
| **C1** | `+ L1` (`--tools Bash,Read,Edit,Write,Grep,Glob,ToolSearch`) | **12,998** | **-10,730** (-45.2%) | **13,072** | **-7,686** (-37.0%) |
| **C1a** | `+ L1` with `Agent` (`Bash,Read,Edit,Write,Grep,Glob,Agent,ToolSearch`) | **14,912** | -8,816 (-37.2%) | **14,986** | -5,772 (-27.8%) |
| **C2** | `+ L1 + L3` (`--strict-mcp-config`, Mast config only) | **12,080** | -11,648 (-49.1%) | **12,154** | -8,604 (-41.5%) |
| **C3** | `+ L1 + L3 + L6` (`Worker 27` Compact + 866-char prompt) | **10,770** | **-12,958** (-54.6%) | **10,844** | **-9,914** (-47.8%) |
| **C4** | `+ L1 + L3 + L6 + L4` (`--settings '{"autoMemoryEnabled":false}'`) | **8,432** | **-15,296** (-64.5%) | **8,432** | **-12,326** (-59.4%) |
| **C5** | `+ L1 + L2 (project,local + attribution:'') + L3 + L4 + L6` | **8,432** | -15,296 (-64.5%) | **8,432** | -12,326 (-59.4%) |

*Projection for live autonomous workers (assuming the Work Outline envelope and initial prompt contribute ~4.5–8k and stay constant across the launch changes):*
- Current live Sonnet workers on `fedora`: **~27.1k** median (`25.1k–28.9k`).
- With **L1 + L3 + L6**: **~17k** median (est. `~15k–19k`).
- With **L1 + L3 + L6 + L4**: **~15k** median (est. `~13k–17k`).

---

## 5. Plan §8 Smoke Checks Summary

| §8 Smoke Check | Result | Evidence |
|---|---|---|
| `--tools`, `--setting-sources`, `--strict-mcp-config` exist with these names on installed Claude Code `2.1.329` | **PASS** | Verified via `claude --help` and live `-p` runs. |
| MCP tools stay reachable via `ToolSearch` under restricted `--tools` without listing MCP tools in `--tools` | **PASS** | Live `ToolSearch` + `mcp__mast-desktop__list_devices` call succeeded under `--tools Bash,Read,Edit,Write,Grep,Glob,ToolSearch`. **Caveat:** omitting `ToolSearch` breaks deferral and eagerly loads MCP schemas (+2,881 tok for 13 tools). |
| `--settings` JSON (including hooks) still applies when user settings are excluded (`--setting-sources project,local` and `""`) | **PASS** | Live `UserPromptSubmit` command hook in `--settings` executed in both modes. **Caveat:** excluding `user` settings drops `~/.claude/settings.json`'s `attribution: {commit: "", pr: ""}` (+210 tok regression & attribution policy violation unless re-passed in `--settings`). |
| `catalog_role` resolves `Worker` for autonomous children on this install | **FAIL (GAP CONFIRMED)** | `narrowed_catalog_role(Some("worker"), None)` returns `None` when the work item lacks `taskSpec`, serving the broad catalog (75 at base), generic `INSTRUCTIONS` and the environment-selected profile. |
| Bonus check: `autoMemoryDirectory: null` disables auto-memory | **FAIL (SPEC FIX NEEDED)** | Leaves `memory_paths.auto` active while unexpectedly dropping synced skills; use `"autoMemoryEnabled": false` instead. |
| Bonus check: Antigravity `report_to_parent` availability | **FAIL (GAP CONFIRMED)** | `report_to_parent` is absent from the sampled Antigravity MCP catalog (64 tools exposed); `artifact_publish` and `send_message` work. |

## 6. Historical fixture and launch commands

The original Python stand-in ran as `/tmp/inv3_mock_mcp.py MODE` and read
`/tmp/inv3_mcp_fixtures.json`. Its `initialize` and `tools/list` responses
returned the selected fixture's instructions and tools. Tool calls returned
empty stub content. The fixture generator read
`git show 6e265f59:crates/mcp/src/tools/tool_catalog.rs`, plus
`crates/proto/src/agent.rs`, `crates/proto/src/context_slice.rs` and
`crates/mcp/src/jsonrpc.rs` from the same commit. It extracted tool names and
descriptions and approximated the input schemas. It applied Compact description
overrides and stripped property descriptions for the four affected tools
(`work_outline_create_user_action_request`, `artifact_render_check`,
`review_publish` and `review_get`). It obtained the peer definitions via
`<home>/.local/bin/mast mcp --peer desktop` using the same JSON-RPC
methods shown in §3. The temporary script and generated fixture files no longer exist. The commands below record the original launch for provenance and require reconstructing the fixture to run again. The corrected catalog and Verifier cases were unmeasured, and the live token deltas remain unverified.

The L5 and L6 startup runs used this launch in `/tmp/inv3-scratch`. Substitute
`full77_full`, `full77_compact`, `worker27_full`, `worker27_compact` or
`verifier18_compact` for the fixture mode:

```sh
cd /tmp/inv3-scratch
fixture='{"mcpServers":{"mast-agent":{"type":"stdio","command":"/tmp/inv3_mock_mcp.py","args":["full77_full"]}}}'
claude -p "Reply with OK." --output-format json --no-session-persistence \
  --strict-mcp-config --mcp-config "$fixture"
```

L6-0 passed `'{"mcpServers":{}}'` as the config. L5-2 and L5-3 added this
entry to `mcpServers` with `peer_full_instr` or `peer_short_instr` as the mode.
L5-4 omitted `--strict-mcp-config` and inherited the live peer:

```json
"mast-peer-desktop": {"type":"stdio","command":"/tmp/inv3_mock_mcp.py","args":["peer_full_instr"]}
```

The three-tool deferred-load probe used the following command in the same
scratch directory with `fixture` set to `worker27_full` or `worker27_compact`:

```sh
claude -p "Use ToolSearch once with query 'select:mcp__mast-agent__work_outline_read_current,mcp__mast-agent__artifact_publish,mcp__mast-agent__report_to_parent' to load those 3 tools, then immediately reply with OK without calling them." \
  --output-format stream-json --verbose --no-session-persistence \
  --tools Bash,Read,Edit,Write,Grep,Glob,ToolSearch \
  --strict-mcp-config --mcp-config "$fixture" \
  --permission-mode bypassPermissions --dangerously-skip-permissions
```

For C0–C5, the original launch ran in `<home>/Work/mast` as
`claude -p "Reply with OK." --output-format json --no-session-persistence`,
with the following arguments. The 200K runs prefixed the command with
`CLAUDE_CODE_DISABLE_1M_CONTEXT=1`. Each row below inherits its predecessor
except where specified.

| Row | Launch arguments |
|---|---|
| C0 | `--mcp-config "$fixture"`, mode `full77_full` |
| C1 | Add `--tools Bash,Read,Edit,Write,Grep,Glob,ToolSearch` |
| C1a | Insert `Agent` before `ToolSearch` in C1's tool list |
| C2 | Use C1's tool list and add `--strict-mcp-config` |
| C3 | Switch fixture mode to `worker27_compact` |
| C4 | Add `--settings '{"autoMemoryEnabled":false}'` |
| C5 | Add `--setting-sources project,local` and use `--settings '{"autoMemoryEnabled":false,"attribution":{"commit":"","pr":""}}'` |

## W9-B candidate settings

Autonomous Claude chats with a required report use project and local settings
and start with auto memory disabled. Reviewers keep Claude's ordinary defaults
so their user agents, including `pr-review`, remain available. The title launch
continues to use its existing empty source list.

To restore user settings for workers, set the following in the Space root's
`.mast/settings.json`.

```json
{
  "claude": {
    "workerSettingSources": ["user", "project", "local"]
  }
}
```

A role's `settings_sources` and `memory_index` in `.mast/context.toml` take
precedence. The usage ledger records the applied values for autonomous runs
under `diagnostics.category = 'claude_launch_settings'`.

Status: W9-B landed on v0.3.1 (L2 `--setting-sources` and L4 `autoMemoryEnabled: false` for autonomous workers; reviewers and interactive chats unchanged). User-facing note: `docs/guide/context-profiles.md`.

## Installed-engine check (a006cf376, 2026-12-02)

The smoke worker's 42,431 tokens was not its first turn. In `context_samples` for
that worker's first Run, 42,431 is the 15th of 57 samples, after about 14 tool
calls (a 39.8 KB shell result among them). The first sample was **24,800**.
Eleven fresh autonomous workers the same evening started at 23,118–27,366. The
requirement (REQ-42/47/54: first turn at most 30k, target at most 25k with W9-B)
holds. Read the first sample of a turn
(`ORDER BY at LIMIT 1` per `turn_id`), never the latest.
