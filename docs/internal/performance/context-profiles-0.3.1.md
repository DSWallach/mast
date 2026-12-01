# Mast v0.3.1 INV-4: W10 Space Context Profiles & Cross-Harness Audit

- **Work item:** INV-4 (`857daa99`) — W10 Space context profiles & cross-harness audit (plan §4 W10, §6 item 5)
- **Base commit:** `origin/v0.3.0` @ `6e265f59ef83be46835760bc49f8d9b567602a1b`
- **Branch:** `work/v031-inv4-context-profiles`
- **Date:** 2026-12-01
- **Mode:** Read-only investigation (no code changes, no Cargo)

## Executive Summary & Gate Verdict

**GO for W10-A / W10-B / W10-C / W10-D** — every W10 investigation gate passes with large headroom:

1. **Current instruction sprawl & drift confirmed (§1):** Across 10 Spaces on laptop (`thinkpad`, 5 Spaces) and desktop (`fedora-dekstop`, 5 Spaces), instruction text is fragmented across Work Outline entries, v2 directives, harness-loaded repo files (`FiliaCare/AGENTS.md` + symlinks), and Claude Code project auto-memory (`MEMORY.md`). In the `mast` Space on laptop, a leaf worker currently receives **3,500–8,791 B** of Work Outline envelope (mixing Coordinator/Manager rules and a stale macOS-imported `/Users/david/...` slot rule) **plus** **3,317 B** of Claude auto-memory (`MEMORY.md`, 22 lines) — **6.8–12.1 KB** (~1,700–3,027 Mast tokens) with conflicting desktop slot rules across three sources.
2. **Draft `.mast/AGENTS.md` passes both packet caps with wide headroom (§2):** Hand-tagging all active `mast` Space operational rules into 18 sections (13,129 B untrimmed, plan-default `<!-- mast: ... -->` tag syntax) compiles to:
   - **Worker Tier 1:** **908 Mast tokens** (3,632 B) generic / **1,296 Mast tokens** (5,183 B) worst-case with all 3 path-scoped groups active — **PASS** (< 3,000 cap, 57%–70% headroom remaining for Layers 1, 2, Work Outline entries, and Layer 4).
   - **Worker Tier 2:** **1,484 Mast tokens** (5,935 B) generic / **1,872 Mast tokens** (7,486 B) worst-case — **PASS** (< 6,000 cap, 69%–75% headroom).
   - Replacing today's `mast` Work Outline bloat + Claude `MEMORY.md` (when paired with W9 L4) cuts leaf-worker instruction bytes by **47%–70%** while eliminating rule drift and stale orchestration instructions.
3. **Cross-harness delivery & non-auto-load verified (§3):** Every harness adapter accepts compiled envelopes far larger than the 6,000-token (~24 KB) Tier-2 cap (Cursor: 64 KiB; Claude Code, Codex, Antigravity ACP, Hermes/other ACP: 256 KiB). Live 24 KB probes confirmed end-to-end delivery without truncation and **zero auto-loading of `.mast/AGENTS.md`** on **Claude Code 2.1.329** (even with `cc-plugin-agents-md@builtin` enabled), **Codex 0.169.0** (`codex app-server`), and **Antigravity ACP 1.5.21** (`agy acp`). Hermes ACP was code-verified (`FIRST_TURN_MAX_BYTES = 256 KiB`, walks git-root → `cwd` only). Cursor (`@cursor/sdk` 1.0.31) is not installed on either host (`installed: false`); adapter code confirms 64 KiB `FirstTurnPrompt` + `repin_prefix` and Cursor's documented rules paths do not include `.mast/AGENTS.md` (live smoke remains a gap until installed).
4. **Key implementation findings for W10-A / W10-D (§4):**
   - `mast/.gitignore` line 17 currently ignores `.mast/`; W10-D must add `!.mast/AGENTS.md` and `!.mast/context.toml` (or narrow `.mast/` to `.mast/artifacts/`) so profile files version with git.
   - `InstructionEnvelope` v2 (`INSTRUCTION_ENVELOPE_VERSION_DIRECTIVES = 2`, `DirectivesSection`) is live on `origin/v0.3.0`; W10-A must preserve v2 directive hashing/rendering and avoid colliding with Work Outline's `MAX_EFFECTIVE_INSTRUCTION_CHARS = 9,000` cap.
   - Omit the dropped-headings footer when `context_read_slice` is absent from a role's capabilities (e.g., `title` role otherwise pays 620 B of unreachable headings on a 115 B prompt).

---

## 1. Space Instruction Inventory (Laptop, Desktop, MacBook)

### 1.1 Host & Peer Reachability

| Device | Mast Device ID | Status | Spaces Audited |
| --- | --- | --- | --- |
| Laptop (`thinkpad`) | `7db75667-93f0-436d-8922-fcd0d80d7d3d` | Local host (v0.3.0) | 5 (`mast`, `FiliaCare`, `PhotoPhind`, `Personal`, `/tmp`) |
| Desktop (`fedora-dekstop`) | `41fe37c6-e91a-49da-b965-8c5c13ac5a69` | Reachable as Mast peer `desktop` & via SSH (v0.3.0) | 5 (`mast`, `BuildQueue`, `.sel`, `david`, `Personal`) |
| MacBook (`davids-macbook-pro`) | — | **Not reachable as a Mast peer** (`list_projects {peer: "macbook"}` returns `no paired device named "macbook"`; absent from `peer-links.json` and desktop `peer-devices.json`; visible only as idle Tailscale node `100.124.220.92`) | Not audited (noted per scope) |

### 1.2 Per-Space Instruction Sources (Bytes on Disk / in `registry1`)

#### Laptop (`thinkpad`)

| Space | Path | Work Outline Entries (bytes by scope) | Directives v2 | Harness-Loaded Repo Files (eager / lazy) | Claude Auto-Memory (`MEMORY.md` / topic files) |
| --- | --- | --- | --- | --- | --- |
| `mast` | `/home/david/Work/mast` | **18 entries / 12,111 B total:** Space root `1` (1,160 B); `Mast development` `6` (5,693 B); `Mast v0.3.0 release build` `4` (2,790 B); `Mast Model Management` `2` (607 B); 4 leaf/sub-items (1,861 B). Single chat inherits Space root + one project subtree (1,160–6,853 B raw; up to 8,791 B rendered envelope) | **9 directives** (1,351 B total): 7 on `Mast Model Management` (1,159 B; 1 superseded `33bb5c29`→`844c2bd5`), 2 on `Mast V0.3..1 Development` (192 B) | Root `CLAUDE.md`/`AGENTS.md`: **0 B** (none). Submodules: none. Skill index: `.claude/skills/mast-ui-render/SKILL.md` (1,276 B on disk; description indexed at launch, body on demand) | **3,317 B** (`MEMORY.md`, 22 lines — eager every Claude launch) + 22 topic files (24,845 B on disk, lazy) |
| `FiliaCare` | `/home/david/Work/FiliaCare` | **5 entries / 6,996 B total:** Space root `1` (396 B, Mermaid layout); `FiliaCare` project `4` (6,600 B: UI design 1,725 B, stack/seams 1,727 B, privacy/consent 1,250 B, clinical safety 1,898 B). Rendered envelope: **7,702 B** | 0 | Root `AGENTS.md` (**6,911 B**, eager) + symlinks `CLAUDE.md -> AGENTS.md` and `GEMINI.md -> AGENTS.md` (verified deduplicated by Claude Code, see §3.3). Agent def `.claude/agents/pr-review.md` (495 B). Skill `.agents/skills/filiacare-ui-design-language/SKILL.md` (11,932 B, lazy body). Plugin `.agents/plugins/filiacare-review/agents/pr-review.md` (30,391 B, lazy). Submodules: none | **252 B** (`MEMORY.md`, 2 lines — eager) + 2 topic files (2,105 B, lazy) |
| `PhotoPhind` | `/home/david/Work/PhotoPhind` | 0 | 0 | None (0 B); submodules: none | None (0 B) |
| `Personal` | `/home/david/.mast/profiles/local/projectless` | 0 | 0 | None (0 B) | None (0 B) |
| `/tmp` | `/tmp` | 0 | 0 | None (0 B) | None (0 B) |

#### Desktop (`fedora-dekstop`)

| Space | Path | Work Outline Entries | Directives v2 | Harness-Loaded Repo Files (eager / lazy) | Claude Auto-Memory (`MEMORY.md` / topic files) |
| --- | --- | --- | --- | --- | --- |
| `mast` | `/home/david/Work/mast` | 0 in `registry1` *(1 historical cached envelope on disk for built-in Manager role: 1,721 B body / 2,346 B rendered)* | 0 | Root `CLAUDE.md`/`AGENTS.md`: **0 B**. Skill `.claude/skills/mast-ui-render/SKILL.md` (1,276 B, lazy body). Submodules: none | **355 B** (`MEMORY.md`, 2 lines — eager) + 2 topic files (3,140 B, lazy) |
| `BuildQueue` | `/home/david/Work/BuildQueue` | 0 | 0 | None (0 B) | None (0 B) |
| `.sel` | `/home/david/.sel` | 0 | 0 | Root: 0 B. Nested: `vim/vim/plugged/vimtex/AGENTS.md` (**7,993 B**, lazy-loaded only if touching subtree). Submodules: none | None (0 B) |
| `david` | `/home/david` | 0 | 0 | Root `CLAUDE.md`/`AGENTS.md`: 0 B (user config dirs sit beneath `/home/david`) | None (0 B) |
| `Personal` | `/home/david/.mast/profiles/local/projectless` | 0 | 0 | None (0 B). *Note:* `/home/david/.mast` is symlinked to `/home/david/.sel/mast`, so Claude Code resolves `Personal` as inside the `.sel` git repo (`memory_paths.auto = -home-david--sel/memory/`) | None (0 B) |

#### User-Level Memory & Config (Both Hosts)

| Source | Laptop (`thinkpad`) | Desktop (`fedora-dekstop`) | Impact on Fresh Chat |
| --- | --- | --- | --- |
| `~/.claude/CLAUDE.md`, `~/.claude/rules/` | Absent (0 B) | Absent (0 B) | 0 B |
| `~/.claude/settings.json` | 91 B (`theme: auto`, empty `attribution`; no plugins/hooks) | 43 B (`theme: auto`, `model: sonnet`; no plugins/hooks) | Minimal |
| `~/.claude.json` user MCP servers | 175,928 B file; **1 user MCP server (`mast-desktop`)** connected in every Space | 177,928 B file; **0 user MCP servers**; **4 `claude.ai` remote connectors** advertised in `mast` (`Claude Docs` connected; `Google Drive`, `Google Calendar`, `Gmail` needs-auth) | **+~2–3k tokens** in tool schemas on every fresh Claude launch (W9 L3 target) |
| `~/.claude/skills/synced/` | 13 active `anthropic-skills:*` `SKILL.md` files (+ 5 `.replaced-*` dirs) | 13 active `anthropic-skills:*` `SKILL.md` files (+ 5 `.replaced-*` dirs) | 13 skill descriptions indexed in system prompt every launch |
| `~/.codex/AGENTS.md`, `~/.codex/config.toml` | No `AGENTS.md`; `config.toml` 319 B (declares `mcp_servers.mast-desktop` + trusted projects) | No `AGENTS.md`; `config.toml` 574 B (enables 5 `openai-primary-runtime` plugins + trusted `mast`) | User MCP/plugins attached per Codex launch |
| `~/.agents/skills/` | **25 skills** (`SKILL.md` total 339,789 B on disk; names + descriptions injected into Antigravity prompt) | Absent (0 B) | Explains Antigravity's ~28–31k starting load on laptop |
| `~/.gemini/GEMINI.md`, `~/.gemini/settings.json` | No `GEMINI.md`; `settings.json` 237 B | Absent (0 B) | Minimal |
| `~/.cursor/` | Absent (0 B) | Absent (0 B) | Cursor not installed |

### 1.3 Detailed Breakdown of Current `mast` Work Outline Entries (Laptop)

Active entries in laptop `registry1` reveal substantial overlap, stale macOS paths, and leakage of Coordinator/Manager rules into leaf workers:

| Scope | Entry ID | Bytes | Summary & W10 Disposition |
| --- | --- | ---: | --- |
| Space root | `d07a508a` | 1,160 | Disk check (`df -h`), desktop 6-slot Cargo policy (`a–d` laptop, `e/f` MacBook), `EngineRpc::handle` workspace nextest, ui-flow slot hold, 250k coordinator handoff → **split by role/path in `.mast/AGENTS.md`** |
| `Mast development` | `0946206c` | 454 | Approval-friendly command shapes → **worker/verifier Tier 2–3 (`normal`)** |
| `Mast development` | `694dd0e8` | 1,630 | Optional Haiku/Luna mid-dev review + full `pr-review` gate + boundary-case testing → **split into Reviewer Rules & Durable-State Contracts** |
| `Mast development` | `efb31b60` | 1,321 | **Stale macOS-imported** 2-slot rule (`/Users/david/Work/mast/target`, 40 GB free, with `[Import note: slot paths above are the source Mac's]`) → **retire macOS paths; keep crate-root touch & scratch cleanup** |
| `Mast development` | `208e5423` | 1,311 | Targeted tests → full affected suites (`mast-engine --test engine`, `mast-ui --lib --test-threads=1`), failure attribution → **worker/verifier (`high`)** |
| `Mast development` | `61266769` | 784 | Manager Required Action ownership & reuse → **coordinator/lead/manager (`high`)** |
| `Mast development` | `ba21d86b` | 1,200 | Smallest useful release, pre-coding failure matrix, 2-round redesign gate → **Durable-State Contracts + Reviewer Rules** |
| `Mast development` | `59d95d4b` | 333 | Wait on Cargo lock; never kill another worktree's build → **folded into Desktop Cargo Build Slots** |
| `Mast v0.3.0 release build` | `9aed471d` | 791 | Superseded 3-slot (`a/b/c`) build concurrency update → **superseded by Space root** |
| `Mast v0.3.0 release build` | `4e2230bf` | 597 | Batch-of-3 cadence & 85% quota cap → **updated to v0.3.1 78%/82% protocol in Coordination (`coordinator,lead,manager`)** |
| `Mast v0.3.0 release build` | `b9aede64` | 779 | Pre-authorized read-only capacity probes → **folded into Desktop Cargo Build Slots (full)** |
| `Mast v0.3.0 release build` | `45a25a5a` | 623 | Auto-mode chain of command (`autoApprove: true`, restart stuck-in-Ask) → **Coordination (`coordinator,lead,manager`)** |
| `Mast Model Management` | `709f57d6` | 304 | Coordinator starts workers that must message it / use `report_to_parent` → **Reporting Discipline** |
| `Mast Model Management` | `60e37d3f` | 303 | Verify open Required Actions before telling user Needs You → **Coordination (`coordinator,lead,manager`)** |
| 4 leaf/sub-items | `d7297094`, `27dbb694`, `1f3b7b70`, `ddec6d74` | 1,861 | Item-specific rollout/queue constraints → **remain on their Work Outline items** |

**Rule-drift example found in live state:** Laptop Cargo slot policy currently disagrees across three live sources: Space root `d07a508a` allows `a–d` with incremental only on `a`; directive `d593700a` on `Mast Model Management` restricts laptop to `a` and `b` only; Claude `MEMORY.md` allows `a, b, d` with incremental on all slots. Consolidating Space-wide rules into versioned `.mast/AGENTS.md` eliminates this three-way split.

### 1.4 Observed Bytes by Space & Role (`diagnostics` Table & Earliest `context_samples`)

Queried read-only from `~/.mast/profiles/local/token-usage.sqlite3` joined with `registry1` spaces on both hosts.

#### Laptop (`thinkpad`) — `diagnostics` Bytes by `(Space, Role, Category)`

| Space | Role | `instruction` (per entry, P50 / Max) | `instructionEnvelope` (N / Min / P50 / Mean / Max B) | `instructionFile` (`availableOnDisk` / `requestedRead` B) | `toolCatalogNames` (P50 / Max B) | `prompt` (P50 / Max B) |
| --- | --- | ---: | --- | --- | ---: | ---: |
| `mast` | `interactive(main)` | 1,160 / 1,986 (n=25) | n=12 · 1,408 / **2,775** / 3,147 / 8,791 | — | 2,063 / 3,635 | 116 / 24,237 |
| `mast` | `orchestrator` | 1,160 / 1,986 (n=172) | n=72 · 3,175 / **3,533** / 4,096 / 8,791 | — | 2,991 / 3,529 | 229 / 8,424 |
| `mast` | `worker` | 779 / 1,986 (n=1,653) | n=516 · 1,408 / **3,500** / 3,374 / 8,791 | `requestedRead` n=6: P50 1,276 (`mast-ui-render`), Max 5,598 (`agy-customizations`) | 2,991 / 3,564 | 1,474 / 18,867 |
| `mast` | `title-generator` | — | — | — | 0 / 0 | 942 / 3,585 |
| `FiliaCare` | `interactive(main)` | 1,725 / 1,898 (n=110) | n=26 · 999 / **7,702** / 6,412 / 7,702 | `availableOnDisk` n=68: **6,911** (`AGENTS.md`) | 1,971 / 2,260 | 108 / 13,278 |
| `FiliaCare` | `orchestrator` | 1,725 / 1,898 (n=45) | n=9 · 7,699 / **7,702** / 7,701 / 7,702 | `availableOnDisk` n=18: **6,911**; `requestedRead` n=2: 11,932 | 0 / 0 | 357 / 3,851 |
| `FiliaCare` | `worker` | 1,725 / 1,898 (n=135) | n=27 · 7,699 / **7,702** / 7,701 / 7,702 | `availableOnDisk` n=54: **6,911**; `requestedRead` n=7: P50 11,932 | 0 / 1,977 | 2,031 / 6,527 |
| `FiliaCare` | `title-generator` | — | — | — | 0 / 0 | 1,055 / 4,749 |
| `Personal` | `interactive(main)` | — | — | — | 2,341 / 2,608 | 93 / 269 |

*(Spaces `PhotoPhind` and `/tmp` have 0 recorded `diagnostics` rows.)*

#### Desktop (`fedora-dekstop`) — `diagnostics` Bytes by `(Space, Role, Category)`

| Space | Role | `instruction` (P50 / Max) | `instructionEnvelope` (N / P50 / Max B) | `toolCatalogNames` (P50 / Max B) | `prompt` (P50 / Max B) |
| --- | --- | ---: | --- | ---: | ---: |
| `mast` | `interactive(main)` | 1,721 / 1,721 (n=2) | n=2 · 2,346 / 2,346 *(builtin Manager role)* | 2,353 / 2,655 | 1,528 / 37,305 |
| `mast` | `orchestrator` | 1,721 / 1,721 (n=2) | n=2 · 2,346 / 2,346 *(builtin Manager role)* | 2,379 / 2,430 | 479 / 3,143 |
| `mast` | `worker` | — | — | 2,353 / 2,620 | 1,038 / 7,581 |
| `mast` | `title-generator` | — | — | 0 / 0 | 1,320 / 1,954 |
| `BuildQueue` | `interactive(main)` | — | — | 2,771 / 2,771 | 1,720 / 2,635 |
| `.sel` | `interactive(main)` | — | — | 2,341 / 2,341 | 41 / 72 |
| `Personal` | `interactive(main)` | — | — | 2,341 / 2,341 | 249 / 249 |

*(Space `david` has 0 recorded `diagnostics` rows.)*

#### Earliest `context_samples` per Chat (Observed Fresh-Chat Starting Load in Mast)

| Host | Space | Role | Claude Code (Chats / P50 tok) | Codex (Chats / P50 tok) | Antigravity (Chats / P50 tok) |
| --- | --- | --- | --- | --- | --- |
| Laptop | `mast` | `worker` | 283 / **26,565** (min 22,459, max 32,830) | 61 / **20,821** | 33 / **30,582** |
| Laptop | `mast` | `orchestrator` | 14 / **27,768** | 2 / **20,045** | 3 / **31,953** |
| Laptop | `mast` | `interactive(main)` | 19 / **36,924** *(includes resumed long chats)* | 2 / **22,400** | 7 / **34,252** |
| Laptop | `FiliaCare` | `worker` | 10 / **28,570** | 4 / **25,659** | 7 / **29,974** |
| Laptop | `FiliaCare` | `interactive(main)` | 8 / **27,857** | 3 / **24,343** | 2 / **30,360** |
| Laptop | `Personal` | `interactive(main)` | 1 / **22,507** | — | — |
| Desktop | `mast` | `worker` | 12 / **23,465** | — | — |
| Desktop | `mast` | `interactive(main)` | 53 / **24,974** | 24 / **16,614** | — |
| Desktop | `BuildQueue` | `interactive(main)` | 5 / **24,495** | — | — |
| Desktop | `.sel` | `interactive(main)` | 1 / **49,875** | — | — |
| Desktop | `Personal` | `interactive(main)` | 1 / **22,684** | — | — |

### 1.5 Live `claude -p` Probe per Space (Standalone Baseline Without Mast MCP / Envelope)

Command run once per Space on each host: `claude -p "Reply with OK." --output-format stream-json --verbose --no-session-persistence --max-turns 1` (model: `claude-sonnet-5-5`; laptop CLI `2.1.329`, desktop CLI `2.1.332`).

| Host | Space | Total Input Tokens | Delta vs Empty Space | Tools | Skills (Project Skills) | Agents | MCP Servers Loaded | Auto-Memory Path |
| --- | --- | ---: | ---: | ---: | --- | ---: | --- | --- |
| Laptop | `/tmp` *(baseline)* | **19,839** | 0 | 36 | 30 (none) | 6 | `mast-desktop` (user) | `-tmp/memory/` (empty) |
| Laptop | `Personal` | **19,866** | +27 | 36 | 30 (none) | 6 | `mast-desktop` (user) | `-home-david--mast-profiles-local-projectless/memory/` (empty) |
| Laptop | `PhotoPhind` | **20,105** | +266 | 36 | 30 (none) | 6 | `mast-desktop` (user) | `-home-david-Work-PhotoPhind/memory/` (empty) |
| Laptop | `mast` | **21,663** | **+1,824** | 36 | 31 (`mast-ui-render`) | 6 | `mast-desktop` (user) | `-home-david-Work-mast/memory/` (**3,317 B `MEMORY.md`**) |
| Laptop | `FiliaCare` | **23,442** | **+3,603** | 36 | 31 (`filiacare-ui-design-language`) | 7 (+`pr-review`) | `mast-desktop` (user) | `-home-david-Work-FiliaCare/memory/` (**252 B**) + **6,911 B `AGENTS.md`** |
| Desktop | `david` *(baseline)* | **19,356** | 0 | 24 | 31 (`claude-approvals` builtin in 2.1.332) | 6 | none | `-home-david/memory/` (empty) |
| Desktop | `BuildQueue` | **19,376** | +20 | 24 | 31 | 6 | none | `-home-david-Work-BuildQueue/memory/` (empty) |
| Desktop | `.sel` | **19,658** | +302 | 24 | 31 | 6 | none | `-home-david--sel/memory/` (empty; nested `vimtex/AGENTS.md` not eagerly loaded) |
| Desktop | `Personal` | **19,678** | +322 | 24 | 31 | 6 | none | `-home-david--sel/memory/` *(via `~/.mast -> ~/.sel/mast` symlink)* |
| Desktop | `mast` | **22,000** | **+2,644** | 32 | 32 (+`mast-ui-render`) | 6 | **4 `claude.ai` connectors** (`Claude Docs`, `Drive`, `Calendar`, `Gmail`) | `-home-david-Work-mast/memory/` (**355 B `MEMORY.md`**) |

**Notable probe observations:**
- Every Claude Code 2.1.329/2.1.332 session loads 4 built-in plugins including **`cc-plugin-agents-md@builtin`**, which auto-loads root `AGENTS.md` alongside `CLAUDE.md` (making §3's `.mast/AGENTS.md` negative test critical).
- Comparing laptop `mast` (21,663 tok standalone) with Mast-launched Claude workers (P50 26,565 tok in `context_samples`), Mast adds ~4.9k tokens today (Work Outline envelope ~0.9k–2.2k tok + `mast-agent` MCP tool schemas ~2.7k–4.0k tok).

---

## 2. Draft `.mast/AGENTS.md` for `mast` Space & Token-Budget Verification

Using plan defaults (path `.mast/AGENTS.md`, comment tag line `<!-- mast: roles=... tiers=... priority=... [variant=...] [paths=...] -->`, `mast` Space only; David has not overridden defaults), we consolidated all active rules from `mast`'s Work Outline entries, `MEMORY.md`, and repo docs into **18 tagged sections** (16 unique headings, including 2 `short`/`full` variant pairs, 3 path-scoped subsystem sections, and 1 `priority=low` crate map). The full draft is in **Appendix A** (13,129 bytes / 3,283 Mast-estimated tokens untrimmed).

### 2.1 Section Inventory

| Section Heading | `roles` | `tiers` | `priority` | `variant` | `paths` | Bytes | Mast Tok (`ceil(B/4)`) |
| --- | --- | --- | --- | --- | --- | ---: | ---: |
| Mast Space Instructions | `worker,verifier,reviewer,coordinator,lead,manager` | `1,2,3` | `high` | — | — | 284 | 71 |
| Crate Map and Repo Layout | `worker,verifier,reviewer,coordinator,lead` | `2,3` | `low` | — | — | 773 | 194 |
| Git, Branches, and Commits *(short)* | `worker,verifier,coordinator,lead` | `1` | `high` | `short` | — | 455 | 114 |
| Git, Branches, and Commits *(full)* | `worker,verifier,reviewer,coordinator,lead` | `2,3` | `high` | `full` | — | 688 | 172 |
| Desktop Cargo Build Slots and Disk Safety *(short)* | `worker,verifier` | `1` | `high` | `short` | — | 655 | 164 |
| Desktop Cargo Build Slots and Disk Safety *(full)* | `worker,verifier,coordinator,lead` | `2,3` | `high` | `full` | — | 1,544 | 386 |
| Approval-Friendly Command Shapes | `worker,verifier` | `2,3` | `normal` | — | — | 469 | 118 |
| Targeted and Full-Suite Verification | `worker,verifier` | `1,2,3` | `high` | — | — | 557 | 140 |
| EngineRpc::handle Stack Guard | `worker,verifier,reviewer` | `1,2,3` | `high` | — | `crates/engine/src/rpc.rs`, `rpc/**`, `agent_tools.rs` | 265 | 67 |
| Durable-State, Proto, and Concurrency Contracts | `worker,reviewer,lead` | `1,2,3` | `high` | — | `crates/proto/**`, `engine/src/{storage,sync,work_queue,merge_queue}/**`, `crates/harness/**` | 558 | 140 |
| UI Preview, Visual Evidence, and Compositor Safety | `worker,verifier,reviewer` | `1,2,3` | `high` | — | `crates/ui/**`, `crates/ui-driver/**`, `scripts/ui-{preview,flow}.sh` | 860 | 215 |
| Docs, Changelog, and Living-Docs Ledger | `worker,reviewer,coordinator,lead` | `1,2,3` | `normal` | — | — | 287 | 72 |
| Friction, Escalation, and Reporting Discipline | `worker,verifier,reviewer` | `1,2,3` | `high` | — | — | 613 | 154 |
| Token-Efficient Working Habits | `worker,verifier,reviewer` | `1,2` | `normal` | — | — | 399 | 100 |
| Reviewer Rules and Review Tiering | `reviewer,coordinator,lead,manager` | `1,2,3` | `high` | — | — | 836 | 209 |
| Coordination, Dispatch, Quota, and Handoff | `coordinator,lead,manager` | `2,3` | `high` | — | — | 1,544 | 386 |
| Manager Status Record | `manager` | `2,3` | `high` | — | — | 523 | 131 |
| Title Generator | `title` | `1,2,3` | `high` | — | — | 115 | 29 |

### 2.2 Compiled Role Slices vs. Packet Caps

Token counts use Mast's exact estimator from `crates/engine/src/context_slice.rs:77-79` (`estimate_tokens(text) = text.len().div_ceil(4)`) alongside a word-based BPE proxy (`ceil(words * 1.33)`). Every non-interactive compiled slice includes the one-line dropped-headings index footer for `context_read_slice {target: "agents:<heading>"}`.

| Role | Tier | Owned-Paths Scenario | Kept / Dropped | Bytes | Mast Tok (`B/4`) | Word-Est Tok | Tier Cap | Headroom for Layers 1, 2, WO & 4 | Verdict |
| --- | :---: | --- | :---: | ---: | ---: | ---: | ---: | ---: | --- |
| `worker` | 1 | Generic (no path matches) | 7 / 9 | 3,632 | **908** | 711 | 3,000 | 2,092 (70%) | **PASS** |
| `worker` | 1 | `crates/engine/src/rpc.rs` + `proto/` | 9 / 7 | 4,375 | **1,094** | 834 | 3,000 | 1,906 (64%) | **PASS** |
| `worker` | 1 | `crates/ui/**` | 8 / 8 | 4,440 | **1,110** | 846 | 3,000 | 1,890 (63%) | **PASS** |
| `worker` | 1 | Worst-case (all 3 path groups) | 10 / 6 | 5,183 | **1,296** | 970 | 3,000 | 1,704 (57%) | **PASS** |
| `worker` | 2 | Generic (no path matches) | 9 / 7 | 5,935 | **1,484** | 1,094 | 6,000 | 4,516 (75%) | **PASS** |
| `worker` | 2 | `crates/engine/src/rpc.rs` + `proto/` | 11 / 5 | 6,678 | **1,670** | 1,217 | 6,000 | 4,330 (72%) | **PASS** |
| `worker` | 2 | `crates/ui/**` | 10 / 6 | 6,743 | **1,686** | 1,229 | 6,000 | 4,314 (72%) | **PASS** |
| `worker` | 2 | Worst-case (all 3 path groups) | 12 / 4 | 7,486 | **1,872** | 1,353 | 6,000 | 4,128 (69%) | **PASS** |
| `verifier` | 1 | Generic | 6 / 10 | 3,386 | **847** | 664 | 3,000 | 2,153 (72%) | **PASS** |
| `verifier` | 2 | `crates/ui/**` | 9 / 7 | 6,497 | **1,625** | 1,183 | 6,000 | 4,375 (73%) | **PASS** |
| `reviewer` | 2 | Generic | 7 / 9 | 4,281 | **1,071** | 752 | 6,000 | 4,929 (82%) | **PASS** |
| `reviewer` | 2 | Worst-case (all 3 path groups) | 10 / 6 | 5,832 | **1,458** | 1,011 | 6,000 | 4,542 (76%) | **PASS** |
| `reviewer` | 3 | `crates/engine/src/rpc.rs` + `proto/` | 8 / 8 | 4,657 | **1,165** | 797 | 6,000 | 4,835 (81%) | **PASS** |
| `coordinator` | 2 / 3 | Generic | 7 / 9 | 6,350 | **1,588** | 1,136 | 6,000 | 4,412 (74%) | **PASS** |
| `lead` | 2 | `crates/proto/**` | 8 / 8 | 6,859 | **1,715** | 1,219 | 6,000 | 4,285 (71%) | **PASS** |
| `manager` | 3 | Generic | 4 / 12 | 3,697 | **925** | 673 | 6,000 | 5,075 (85%) | **PASS** |
| `title` | 1 | Generic *(with / without dropped index)* | 1 / 15 | 735 *(115)* | **184** *(29)* | 123 *(20)* | 3,000 | 2,816 *(2,971)* | **PASS** *(see §4.3)* |
| `interactive` | 3 | C1 default (`deliver nothing extra`) | 0 / — | **0** | **0** | 0 | 6,000 | — | **C1 byte-identical** |

**Net comparison against current `mast` Space instruction load (laptop):**
- Today: leaf worker inherits **3,500–8,791 B** Work Outline envelope + **3,317 B** Claude `MEMORY.md` = **6,817–12,108 B** (~1,705–3,027 Mast tokens), with stale macOS rules and coordinator-only rules mixed in.
- With W10 `.mast/AGENTS.md` (+ W9 L4 disabling auto-memory for autonomous workers): Tier 1 worker receives **3,632–4,440 B** (generic / single-subsystem) and Tier 2 worker receives **5,935–6,743 B** — net **47%–70% reduction for Tier 1** and **neutral-to-44% reduction for Tier 2**, with zero tag revisions needed.

---

## 3. Cross-Harness Delivery & `.mast/AGENTS.md` Auto-Load Audit

### 3.1 Adapter Delivery Channels & Configured Ceilings (Code Audit @ `6e265f59e`)

| Harness | Source File | Delivery Channel | Replace Strategy | `max_bytes` | Fits 24 KB Tier-2 Envelope? | Installed on Laptop / Desktop? |
| --- | --- | --- | --- | ---: | :---: | --- |
| **Claude Code** | `crates/harness/src/claude/instructions.rs:28,128` | `SystemPromptAppend` (`--append-system-prompt-file <sha>.md` + `--system-prompt-snapshot off`) | `RespawnResume` | **256 KiB** (262,144 B) | Yes (10.7x headroom) | Yes (`2.1.329`) / Yes (`2.1.332`) |
| **Codex** | `crates/harness/src/codex/instructions.rs:28,75` | `DeveloperInstructions` (`developerInstructions` on `thread/start` & `thread/resume` JSON-RPC) | `FreshSession` | **256 KiB** (262,144 B) | Yes (10.7x headroom) | Yes (`0.169.0`) / Yes (`0.171.0`) |
| **Cursor** | `crates/harness/src/cursor/instructions.rs:29,69,85` + `shim.mjs:14-18` | `FirstTurnPrompt` (JSONL stdin to `@cursor/sdk` 1.0.31 shim, plus `repin_prefix` after `summary-completed`) | `FreshSession` | **64 KiB** (65,536 B) | Yes (2.7x headroom) | **No / No** (`installed: false`) |
| **ACP: Antigravity (`agy`)** | `crates/harness/src/acp/mod.rs:1053-1059,2379-2386` | `SystemPromptAppend` (`_meta.antigravity.systemPrompt.append` on `session/new` & `session/load`) | `RespawnResume` | **256 KiB** (262,144 B) | Yes (10.7x headroom) | Yes (`1.5.21`) / Yes (`1.5.21`) |
| **ACP: Hermes / Devin / Grok / Pi** | `crates/harness/src/acp/mod.rs:77-85,1066-1074` | `FirstTurnPrompt` (prepended to first `session/prompt`; slash-command first turn rejected) | `FreshSession` | **256 KiB** (262,144 B) | Yes (10.7x headroom) | Hermes: No / Yes (others: No / No) |

### 3.2 Live Empirical Verification (24 KB Envelope + `.mast/AGENTS.md` Non-Auto-Load)

In an isolated temporary git repository containing `.mast/AGENTS.md` (with a unique sentinel instruction and **no** root `CLAUDE.md`/`AGENTS.md`), each installed harness was sent a **~24,043–24,088 B** (~6,000-token) synthetic compiled envelope carrying distinct head and tail markers through Mast's exact delivery channel, with tool execution disabled/forbidden so only auto-loaded context and the delivered envelope were visible:

| Harness & Version | Test Method | Envelope Size | Head & Tail Markers Intact? | Auto-Loaded `.mast/AGENTS.md`? | Measured Tokens / Evidence |
| --- | --- | ---: | :---: | :---: | --- |
| **Claude Code `2.1.329`** | `claude -p ... --append-system-prompt-file <24k> --system-prompt-snapshot off --tools ""` (`cc-plugin-agents-md@builtin` active) | 24,043 B | **YES** (`INV4_ENVELOPE_HEAD_3182, INV4_ENVELOPE_TAIL_9456`) | **NO** (`saw_dotmast: false`) | `total_input_tokens: 16,135`; rc=0 |
| **Codex `0.169.0`** | `codex app-server` JSON-RPC `thread/start {developerInstructions: <24k>}` + `turn/start` (3-way control: empty repo vs 6,662 B `.mast/AGENTS.md` without envelope vs with 24 KB envelope) | 24,088 B | **YES** (`BLUEBERRY MANGO` echoed verbatim; no truncation) | **NO** (6,662 B `.mast/AGENTS.md` added **+2 tokens** — dir name `dotmast` vs `empty` — and `PINEAPPLE` rule ignored) | `inputTokens`: 20,239 (empty) → 20,241 (`.mast/AGENTS.md`, no env) → 24,768 (+24 KB env) |
| **Antigravity ACP (`agy` `1.5.21`)** | `agy acp --dangerously-skip-permissions` JSON-RPC `session/new {_meta.antigravity.systemPrompt.append: <24k>}` + `session/prompt` | 24,043 B | **YES** (`INV4_ENVELOPE_HEAD_3182, INV4_ENVELOPE_TAIL_9456`) | **NO** (`saw_dotmast: false`) | `stopReason: end_turn`, `usage_update.used: 20,501 / 1,048,576` |
| **Hermes ACP** *(secondary ACP, desktop)* | Static audit of installed `/home/david/.hermes/hermes-agent/agent/prompt_builder.py:1624-1635` & `coding_context.py:38` | 256 KiB cap | Code-verified (`FirstTurnPrompt`) | **NO** (walks `AGENTS.override.md`/`AGENTS.md`/`agents.md`, `CLAUDE.md`, `.cursorrules`, `.hermes.md` strictly from git root → `cwd`; never descends into `.mast/`) | Static verification |
| **Cursor (`@cursor/sdk` `1.0.31`)** | Adapter code audit (`crates/harness/src/cursor/{instructions.rs,mod.rs,shim.mjs}`) | 64 KiB cap | Code-verified (`FirstTurnPrompt` + `repin_prefix` on `summary-completed`) | **NO** (Cursor auto-loads `.cursor/rules/*.mdc`, `.cursorrules`, root `AGENTS.md`, `CLAUDE.md` — not `.mast/AGENTS.md`) | **Gap:** `@cursor/sdk` not installed on laptop or desktop (`installed: false`); run live smoke once installed on a test host |

### 3.3 Ancillary Check: Claude Code Symlink Deduplication (`FiliaCare`)

Because `FiliaCare` symlinks `CLAUDE.md -> AGENTS.md` (6,911 B) and Claude Code 2.1.329 enables `cc-plugin-agents-md@builtin`, we tested whether Claude Code double-loads symlinked pairs in a clean temp repo (`--tools ""`):
- `AGENTS.md` only (~6.7 KB): **10,866** input tokens.
- `AGENTS.md` + symlink `CLAUDE.md -> AGENTS.md`: **10,902** input tokens (+36 tokens — filename metadata only).

Claude Code **does deduplicate** symlinked `CLAUDE.md -> AGENTS.md`. `FiliaCare`'s +3,337-token delta over `PhotoPhind` in §1.5 is legitimate combined overhead from `AGENTS.md` (~1.7k tok) + `.agents/skills/filiacare-ui-design-language` + `.claude/agents/pr-review.md` + `MEMORY.md` + git status.

---

## 4. Concrete Recommendations & Gotchas for W10 Implementation

1. **`.gitignore` carve-out in `mast` (W10-D):** Line 17 of `mast/.gitignore` ignores all of `.mast/`. Because W10's `.mast/AGENTS.md` and `.mast/context.toml` are versioned sources of truth while `.mast/artifacts/` remains local scratch, W10-D must update `.gitignore` (e.g., `!.mast/AGENTS.md` and `!.mast/context.toml`, or replace `.mast/` with `.mast/artifacts/`).
2. **Envelope v2 compatibility & 9,000-char Work Outline budget (W10-A):** `InstructionEnvelope` v2 (`INSTRUCTION_ENVELOPE_VERSION_DIRECTIVES = 2`, `DirectivesSection`, `canonical_revision_hash_v2`) landed on `origin/v0.3.0`. W10-A must keep `DirectivesSection` intact and compile `.mast/AGENTS.md` into packet layer 3 / rendered envelope **outside** Work Outline's `MAX_EFFECTIVE_INSTRUCTION_CHARS = 9,000` (`crates/proto/src/work_outline.rs:84`), while keeping the combined rendered envelope well below Cursor's **64 KiB** ceiling (our worst-case Tier-2 worker slice 7.5 KB + 9 KB Work Outline + directives is ~18 KB — 3.5x below 64 KiB).
3. **Suppress dropped-headings index when `context_read_slice` is absent (W10-A):** For `title` (or any profile whose capabilities exclude `context_read_slice`), appending the 15-heading index adds 620 B (155 tokens) on top of a 115 B prompt for sections the chat cannot fetch. Omit the footer when `context_read_slice` is not exposed.
4. **Worktree lookup order (W10-A):** Worker chats in `mast` run inside `<space>/.worktrees/<branch>`. W10-A should read `.mast/{AGENTS.md,context.toml}` from the worktree root first and fall back to the Space root so untracked/in-progress Space edits still apply.
5. **Pair W10-D with W9 L4 & Work Outline cleanup:** Once `.mast/AGENTS.md` ships for `mast`, disable Claude auto-memory (`autoMemoryDirectory: null`) for autonomous workers (W9 L4) and archive superseded/stale Work Outline entries (`efb31b60` macOS slots, `9aed471d` old 3-slot rule) so workers do not double-pay for duplicated or contradictory instructions.
6. **Cursor live smoke gap:** Record a follow-up smoke test when a host with `@cursor/sdk` installed is available; all other harnesses (Claude Code, Codex, Antigravity ACP) are empirically verified at 24 KB.

---

## Appendix A: Hand-Tagged Draft `.mast/AGENTS.md` for the `mast` Space

```markdown
# Mast Space Instructions

<!-- mast: roles=worker,verifier,reviewer,coordinator,lead,manager tiers=1,2,3 priority=high -->
Mast is a Rust + GPUI native desktop app (macOS/Linux) managing multi-agent coding sessions around a Work Outline. Keep changes scoped to your assigned paths; never touch interactive/parentless chat behavior when implementing autonomous-only features (C1).

## Crate Map and Repo Layout
<!-- mast: roles=worker,verifier,reviewer,coordinator,lead tiers=2,3 priority=low -->
- `crates/proto`: wire types, CRDT/envelope contracts (`work_outline_instructions.rs`, `context_slice.rs`, `agent_tools.rs`).
- `crates/engine`: RPC handlers (`rpc.rs`), agent tools (`agent_tools.rs`), context packets (`context_slice.rs`), storage, sync, queues, wakes.
- `crates/harness`: provider adapters (`claude/`, `codex/`, `cursor/`, `acp/`), capability/instruction delivery.
- `crates/mcp`: MCP JSON-RPC server and tool catalogs (`jsonrpc.rs`, `tools/tool_catalog.rs`).
- `crates/ui` & `crates/ui-driver`: GPUI desktop UI and offscreen flow/preview driver (`crates/theme`, `crates/preview`, `crates/syntax`).
- `crates/doc`, `crates/sync`, `crates/rpc`, `crates/update`, `apps/mast`, `apps/mast-gallery`, `tools/mast-metrics`, `docs/`.

## Git, Branches, and Commits
<!-- mast: roles=worker,verifier,coordinator,lead tiers=1 priority=high variant=short -->
- Branch from the assigned base SHA as `work/<release>-<item>-<slug>`; never use a `mast/*` branch name.
- After `git worktree add`, immediately call `bind_chat_worktree` with the worktree's `git rev-parse --show-toplevel` path.
- Never include agent attribution, `Co-Authored-By`, or `Generated with` trailers in commit messages.
- Commit and push your branch before calling `report_to_parent` with `{testedSha, evidence}`.

## Git, Branches, and Commits
<!-- mast: roles=worker,verifier,reviewer,coordinator,lead tiers=2,3 priority=high variant=full -->
- Branch from the assigned base SHA as `work/<release>-<item>-<slug>`; integration lands via the merge queue onto `refs/mast/int/<project>/*`. Never create a `mast/*` branch name.
- Immediately after `git worktree add` (and on resume), call `bind_chat_worktree` with the absolute `git rev-parse --show-toplevel` path once per repository worktree.
- Commit messages must contain no agent attribution (`Co-Authored-By`, `Generated with`, or agent author/committer). Naming providers/models as product features in code or docs is fine.
- Keep commits scoped to owned paths; push the tested branch and report exact `{testedSha, evidence}` in `report_to_parent`.

## Desktop Cargo Build Slots and Disk Safety
<!-- mast: roles=worker,verifier tiers=1 priority=high variant=short -->
- Never run `cargo` on the laptop; run all Cargo builds/tests on `desktop` via `build_enqueue` (or `scripts/remote-cargo.sh start --admit` for manual slot runs).
- Check free space (`ssh desktop 'df -Pk /home | tail -1'`) before heavy jobs; aim for ~50 GiB free and hold new Cargo work below 15 GiB.
- Each desktop slot (`a`–`d` laptop; `e`/`f` MacBook `--owner macbook`) owns one worktree and `~/Work/mast-target-<slot>`; never share a target dir or kill another job. Max 2 heavy jobs in `a`–`d` at load < 24 and >= 12 GB RAM free.
- After `build_wait`, end your turn and let Mast wake you on completion.

## Desktop Cargo Build Slots and Disk Safety
<!-- mast: roles=worker,verifier,coordinator,lead tiers=2,3 priority=high variant=full -->
- **Never run Cargo on the laptop.** Queue builds on `desktop` with `build_enqueue {idempotencyKey, argv, cwd, headSha, host: "desktop", label}` followed by `build_wait {jobId}`, then end your turn so Mast wakes you on exit. For direct slot invocation, use `scripts/remote-cargo.sh start --admit` (`--quiet-window` for benchmarks).
- **Disk safety:** check `df -h .` / `ssh desktop 'df -Pk /home | tail -1'` before heavy Rust builds or tests. Aim for ~50 GiB free; hold new Cargo work below 15 GiB.
- **Slot discipline:** desktop has 6 slots (`a`–`d` for laptop; `e`/`f` for MacBook `--owner macbook`). Each slot owns one exclusive worktree and `~/Work/mast-target-<slot>` (incremental only on `a`; `CARGO_INCREMENTAL=0` on other slots unless explicitly authorized). Never mutate another owner's worktree, share a target across concurrent jobs, or stop another job waiting on a lock.
- **Memory admission:** desktop is memory-bound (~31 GB RAM). At most 2 heavy jobs in `a`–`d` and 1 in `e`/`f` (engine/UI builds, multi-crate clippy, workspace nextest for its entire run), started only at load < 24 with >= 12 GB available.
- **On slot switch:** touch changed crate roots (including `crates/proto/src/lib.rs` when protocol types change). Clean up disposable test homes once finished; never prune a live slot's target dir.
- **Read-only capacity probes** (`df`, `ps`, `pgrep`, `scripts/remote-cargo.sh status`) are pre-authorized; never raise a Required Action for a capacity check or slot wait.

## Approval-Friendly Command Shapes
<!-- mast: roles=worker,verifier tiers=2,3 priority=normal -->
- Keep sandbox-escalated commands in shapes Space approval rules match: run file edits/`touch` separately rather than chained before a preview or test; invoke `cargo nextest` via `PATH` (never a `/tmp` binary); redirect logs to one plain file directly in `/tmp` (`> /tmp/<name>.log 2>&1`); pass preview options via flags or `MAST_PREVIEW_*=<value>` without paths; filter `ps` with `| rg`, `| head -n N`, or `| cut`, not `awk`/`sed`.

## Targeted and Full-Suite Verification
<!-- mast: roles=worker,verifier tiers=1,2,3 priority=high -->
- Iterate with targeted crate tests first (`cargo nextest run -p <crate> <filter>`).
- Full engine integration: `cargo nextest run -p mast-engine --test engine`.
- Full UI merge check: `cargo test -p mast-ui --lib -- --test-threads=1` (single process/thread for GPUI shared test state).
- If a full suite fails unexpectedly, keep the log with exact test name, assertion/panic, and SHA; rerun individually under matching runner/sandbox and compare against the exact base SHA before attributing to baseline or sandbox.

## EngineRpc::handle Stack Guard
<!-- mast: roles=worker,verifier,reviewer tiers=1,2,3 priority=high paths=crates/engine/src/rpc.rs,crates/engine/src/rpc/**,crates/engine/src/agent_tools.rs -->
- Any change to `crates/engine/src/rpc.rs` or `EngineRpc::handle` requires `cargo nextest run --workspace` as its own heavy desktop job. Per-crate test runs miss the 2 MiB stack-overflow guard exercised by `assistant_management_*`.

## Durable-State, Proto, and Concurrency Contracts
<!-- mast: roles=worker,reviewer,lead tiers=1,2,3 priority=high paths=crates/proto/**,crates/engine/src/storage/**,crates/engine/src/sync/**,crates/engine/src/work_queue/**,crates/engine/src/merge_queue/**,crates/harness/** -->
- Before implementing changes to persistence, sync, permissions, wire protocol (`crates/proto`), quota/handoff, or queues, agree on the failure matrix with the reviewer: replay/idempotency, process restart, stale or missing ref, competing cancellation, and mixed-version upgrade compatibility (additive `#[serde(default)]` fields).
- Exercise the hardest user-visible acceptance case through the real entry point; cover lost-reply retries, fresh-client restart, and intervening user edits where applicable.

## UI Preview, Visual Evidence, and Compositor Safety
<!-- mast: roles=worker,verifier,reviewer tiers=1,2,3 priority=high paths=crates/ui/**,crates/ui-driver/**,scripts/ui-preview.sh,scripts/ui-flow.sh -->
- Follow `.claude/skills/mast-ui-render/SKILL.md` and `docs/internal/ui-preview.md`.
- Interactive UI changes: run `scripts/ui-flow.sh --publish` (seed engine data only, drive state via UI actions) and attach the light storyboard artifact link and manifest verdict.
- Single-screen styling changes: render one Mast light-theme image with `scripts/ui-preview.sh --light-only` (never a light/dark grid or hand crop), verify manifest SHA/branch/dirty=false, and publish with `artifact_publish {kind: "image"}`.
- Desktop `ui-flow` / offscreen preview over SSH bypasses `remote-cargo.sh` locking: hold a desktop Cargo slot and never run during a quiet window.
- **No nested Wayland compositors on Fedora:** never launch `kwin_wayland --virtual` or other GUI/compositor tools without explicit per-run approval.

## Docs, Changelog, and Living-Docs Ledger
<!-- mast: roles=worker,reviewer,coordinator,lead tiers=1,2,3 priority=normal -->
- Docs travel with code: add `docs/changelog.d/<item>.md` and update the user guide or internal reference page affected by the change.
- Clear any owed entries in the living-docs ledger (`docs/internal/living-docs.md`) before the release gate.

## Friction, Escalation, and Reporting Discipline
<!-- mast: roles=worker,verifier,reviewer tiers=1,2,3 priority=high -->
- File `report_friction` for any re-run flaky test, tool failure, permission block, or workflow issue (notes in status docs or transcripts are invisible to Mast).
- **Required Actions are for user decisions only.** Never raise a Required Action for a slot wait, build wait, or quota reset — report status to your parent and end the turn.
- Workers finish with `report_to_parent` (STATUS / RESULT / NEXT, concise) including `completion: {testedSha, evidence}`. If `report_to_parent` is absent on your harness, use `send_message` to your parent and note the gap.

## Token-Efficient Working Habits
<!-- mast: roles=worker,verifier,reviewer tiers=1,2 priority=normal -->
- Read plans via `context_read_slice` instead of loading whole plans; use `offset`/`limit` or symbol search on files > 300 lines.
- Run `git diff --stat` before full `git diff`; batch independent read/search calls in parallel.
- Do not poll `build_status` or `wait_for_turn` in loops: after `build_wait` or spawning async work, end the turn and rely on Mast wakes.

## Reviewer Rules and Review Tiering
<!-- mast: roles=reviewer,coordinator,lead,manager tiers=1,2,3 priority=high -->
- Reviewers run with workspace-write sandbox (so read-only Bash/git/test checks work) and MUST NOT commit, push, or call `work_outline_set_status` on the reviewed item.
- Cross-family review when possible. Review tiers (never `low`): **Opus medium** for engine, harness, quota, merge-queue, durable-state, and proto paths; **Sonnet high** for UI, docs, scripts, and self-contained features; optional focused **Haiku/Luna** check mid-dev only for a named unresolved risk.
- Cite concrete findings with file/line, triggering scenario, and smallest fix or regression test. Pin the final CLEAR verdict to the exact candidate and base SHAs. Batch non-blocking nits into `deferred-nits.md`.
- If two review rounds reopen the same mechanism, escalate to redesign or narrow scope rather than another patch.

## Coordination, Dispatch, Quota, and Handoff
<!-- mast: roles=coordinator,lead,manager tiers=2,3 priority=high -->
- **One chat per item:** start fresh autonomous worker chats (`newChat: true`, `autoApprove: true`, 200k default Claude context window) and archive finished workers. Never interrupt a running chat to switch models; restart stuck-in-Ask chats (>10 min) in Auto.
- **Model tiers:** Claude Haiku-tier = `claude-haiku-5-5`; Codex worker = `gpt-6.1-terra` (`sol` = Opus-tier); Antigravity worker = `gemini-4-neon` (`carbon` = Opus-tier). Prefer Space/project role model defaults unless overriding.
- **Quota protocol:** check `quota_status` / `python3 -B scripts/check-quotas.py` before dispatch. Soft cap 78% (drain in-flight, stop new dispatches on provider); pause at 82% or all signed-in providers >= 78%; target <= 60% of in-flight workers on one provider when two are < 70%.
- **Orchestrator handoff:** coordinating chats (Manager, coordinator, Lead with live workers) use 250k context window and hand off via `hand_off_orchestrator` at ~250k (300k hard ceiling) at a quiet point after updating state docs. Keep summaries short; never stop running jobs.
- **Needs You hygiene:** verify open Required Actions with `work_outline_read_current` / `work_outline_read_subtree` before telling the user something is waiting in Needs You (pending instruction proposals alone do not appear there). Reuse existing Required Actions for the same decision across retries and handoffs.
- **State-doc edits:** scripted inserts into state docs must assert the anchor exists exactly once and re-read after writing.

## Manager Status Record
<!-- mast: roles=manager tiers=2,3 priority=high -->
- Managers coordinate and never edit repo files or run builds/tests. Never block with `wait: true` or `wait_for_turn`.
- At the end of every state-changing turn, publish the standalone Manager status with `artifact_publish {role: "manager-status", title: "Manager status", content: ...}` starting with `Updated: <date/time>` and the ordered `##` sections: Goals and priorities; Active work items and workers; Decisions; Open questions; Standing preferences; Recent user requests (last 5 verbatim).

## Title Generator
<!-- mast: roles=title tiers=1,2,3 priority=high -->
- Return a concise 3–6 word title describing the task; no punctuation wrapper, no tool calls.
```
