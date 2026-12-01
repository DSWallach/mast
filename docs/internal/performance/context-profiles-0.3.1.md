# Mast v0.3.1 INV-4: W10 Space Context Profiles & Cross-Harness Audit

- **Work item:** INV-4 — W10 Space context profiles & cross-harness audit (plan §4 W10, §6 item 5)
- **Base commit:** `origin/v0.3.1` @ `6e265f59ef83be46835760bc49f8d9b567602a1b`
- **Branch:** `work/v031-inv4-context-profiles`
- **Date:** 2026-12-01
- **Mode:** Read-only investigation (no code changes, no Cargo)

## Executive Summary & Gate Verdict

The inventory and draft profile budgets support proceeding with W10 implementation. The Cursor runtime gate remains open.

1. **Instruction inventory (§1).** Ten Spaces were audited across the laptop and desktop. The laptop substituted for the unreachable MacBook. Laptop Mast workers had a Work Outline envelope P50 of **3,500 B** and a maximum of **8,791 B**. Claude project auto-memory added **3,317 B**, and the three instruction sources disagreed on slot policy.
2. **Draft profile budgets (§2).** The revised appendix passes the worker caps in every sampled path scenario, at 923–1,311 tokens for Tier 1 and 1,501–1,889 for Tier 2. The figures cover the profile slice only. W10 defers Work Outline retirement, so measure the profile alongside existing instructions before claiming net savings.
3. **Harness evidence (§3).** About 24 KB marker probes support envelope delivery and `.mast/AGENTS.md` non-load in the tested Claude Code 2.1.329, Codex 0.169.0, and Antigravity ACP 1.5.21 setups. The probes measure marker visibility. Full byte fidelity is unverified. Cursor was unavailable for runtime testing. The Hermes static audit is supplementary.
4. **Implementation notes (§4).** Keep the versioned profile files visible to Git, preserve the envelope v2 directive budgets, and suppress the dropped-headings footer when `context_read_slice` is unavailable.

---

## 1. Space Instruction Inventory (Laptop, Desktop, MacBook)

### 1.1 Host coverage

| Host | Audit coverage |
| --- | --- |
| Laptop | Five Spaces. Substituted for the MacBook. |
| Desktop | Five Spaces. Sampled remotely. |
| MacBook | Unreachable as a Mast peer during the audit. |

Space labels below are aliases, except for Mast itself. Byte counts refer to the original measured sources.

### 1.2 Per-Space Instruction Sources (Bytes on Disk or in the Registry)

#### Laptop

| Space | Work Outline Entries (bytes by scope) | Directives v2 | Harness-Loaded Repo Files (eager / lazy) | Claude Auto-Memory (`MEMORY.md` / topic files) |
| --- | --- | --- | --- | --- |
| `mast` | **19 entries / 13,451 B total:** Space root `1` (1,160 B); `Mast development` `7` (7,033 B); `Mast v0.3.0 release build` `4` (2,790 B); `Mast Model Management` `2` (607 B); 4 leaf/sub-items (1,861 B). Single chat inherits Space root + one project subtree (1,160–8,193 B raw; up to 8,791 B rendered envelope) | **9 directives** (1,351 B total): 7 on `Mast Model Management` (1,159 B; 1 superseded), 2 on `Mast V0.3..1 Development` (192 B) | Root `CLAUDE.md`/`AGENTS.md`: **0 B** (none). Submodules: none. Skill index: `.claude/skills/mast-ui-render/SKILL.md` (1,276 B on disk; description indexed at launch, body on demand) | **3,317 B** (`MEMORY.md`, 22 lines — eager every Claude launch) + 22 topic files (24,845 B on disk, lazy) |
| `Laptop A` | **5 entries / 6,996 B total:** Space root `1` (396 B); `Laptop A` project `4` (6,600 B: 1,725 B, 1,727 B, 1,250 B, 1,898 B). Rendered envelope: **7,702 B** | 0 | Root `AGENTS.md` (**6,911 B**, eager) + symlinks `CLAUDE.md -> AGENTS.md` and `GEMINI.md -> AGENTS.md` (verified deduplicated by Claude Code, see §3.3). Project agent (495 B). Project skill (11,932 B, lazy body). Project plugin agent (30,391 B, lazy). Submodules: none | **252 B** (`MEMORY.md`, 2 lines — eager) + 2 topic files (2,105 B, lazy) |
| `Laptop B` | 0 | 0 | None (0 B); submodules: none | None (0 B) |
| `Projectless` | 0 | 0 | None (0 B) | None (0 B) |
| `Laptop baseline` | 0 | 0 | None (0 B) | None (0 B) |

#### Desktop

| Space | Work Outline Entries | Directives v2 | Harness-Loaded Repo Files (eager / lazy) | Claude Auto-Memory (`MEMORY.md` / topic files) |
| --- | --- | --- | --- | --- |
| `mast` | 0 in `registry1` *(1 historical cached envelope on disk for built-in Manager role: 1,721 B body / 2,346 B rendered)* | 0 | Root `CLAUDE.md`/`AGENTS.md`: **0 B**. Skill `.claude/skills/mast-ui-render/SKILL.md` (1,276 B, lazy body). Submodules: none | **355 B** (`MEMORY.md`, 2 lines — eager) + 2 topic files (3,140 B, lazy) |
| `Desktop A` | 0 | 0 | None (0 B) | None (0 B) |
| `Desktop B` | 0 | 0 | Root instructions: 0 B. Nested `AGENTS.md` (**7,993 B**, lazy-loaded only if touching subtree). Submodules: none | None (0 B) |
| `Desktop baseline` | 0 | 0 | Root `CLAUDE.md`/`AGENTS.md`: 0 B | None (0 B) |
| `Projectless` | 0 | 0 | None (0 B) | None (0 B) |

#### User-Level Memory and Configuration

| Source | Laptop | Desktop |
| --- | --- | --- |
| Claude user instructions and rules | 0 B | 0 B |
| Claude settings file | 91 B | 43 B |
| Claude user state file | 175,928 B | 177,928 B |
| Claude synced skills | 13 active descriptions | 13 active descriptions |
| Codex user instructions and configuration | 0 B instructions, 319 B configuration | 0 B instructions, 574 B configuration |
| User-level skills discoverable by Antigravity | 25 skills, 339,789 B on disk | 0 B |
| Gemini user instructions and settings | 0 B instructions, 237 B settings | 0 B |

### 1.3 Detailed Breakdown of Current `mast` Work Outline Entries (Laptop)

The read-only inventory queried the registry snapshot with `SELECT bytes FROM snapshots WHERE doc_id = 'registry1'` in the document database. It excluded deleted rows, selected active `workItemInstructions`, grouped by Space and work-item scope, and summed UTF-8 bytes of `fields.text`. The laptop snapshot on 2026-12-01 at about 16:17 EST contains seven active Mast development entries. The original tally omitted the 333 B Cargo lock entry, and the reported 5,693 B subtotal also differed from the six listed entries (6,700 B). The corrected subtotal is 7,033 B, and the Space total is 13,451 B across 19 entries.

| Scope | Bytes | Summary & W10 Disposition |
| --- | ---: | --- |
| Space root | 1,160 | Disk check (`df -h`), desktop 6-slot Cargo policy (`a–d` laptop, `e/f` MacBook), `EngineRpc::handle` workspace nextest, ui-flow slot hold, 250k coordinator handoff → **split by role/path in `.mast/AGENTS.md`** |
| `Mast development` | 454 | Approval-friendly command shapes → **worker/verifier Tier 2–3 (`normal`)** |
| `Mast development` | 1,630 | Optional Haiku/Luna mid-dev review + full `pr-review` gate + boundary-case testing → **split into Reviewer Rules & Durable-State Contracts** |
| `Mast development` | 1,321 | **Stale macOS-imported** 2-slot rule → **retire macOS paths; keep crate-root touch & scratch cleanup** |
| `Mast development` | 1,311 | Targeted tests → full affected suites (`mast-engine --test engine`, `mast-ui --lib --test-threads=1`), failure attribution → **worker/verifier (`high`)** |
| `Mast development` | 784 | Manager Required Action ownership & reuse → **coordinator/lead/manager (`high`)** |
| `Mast development` | 1,200 | Smallest useful release, pre-coding failure matrix, 2-round redesign gate → **Durable-State Contracts + Reviewer Rules** |
| `Mast development` | 333 | Wait on Cargo lock; never kill another worktree's build → **folded into Desktop Cargo Build Slots** |
| `Mast v0.3.0 release build` | 791 | Superseded 3-slot (`a/b/c`) build concurrency update → **superseded by Space root** |
| `Mast v0.3.0 release build` | 597 | Batch-of-3 cadence & 85% quota cap → **updated to v0.3.1 78%/82% protocol in Coordination (`coordinator,lead,manager`)** |
| `Mast v0.3.0 release build` | 779 | Pre-authorized read-only capacity probes → **folded into Desktop Cargo Build Slots (full)** |
| `Mast v0.3.0 release build` | 623 | Auto-mode chain of command (`autoApprove: true`, restart stuck-in-Ask) → **Coordination (`coordinator,lead,manager`)** |
| `Mast Model Management` | 304 | Coordinator starts workers that must message it / use `report_to_parent` → **Reporting Discipline** |
| `Mast Model Management` | 303 | Verify open Required Actions before telling user Needs You → **Coordination (`coordinator,lead,manager`)** |
| 4 leaf/sub-items | 1,861 | Item-specific rollout/queue constraints → **remain on their Work Outline items** |

**Rule drift.** The Space root, a project directive, and Claude project memory disagreed on desktop slot eligibility and incremental builds.

### 1.4 Observed Bytes by Space & Role (`diagnostics` Table & Earliest `context_samples`)

The read-only analytics queries covered all retained rows at the 2026-12-01 snapshots (laptop about 16:19:41 EST, desktop about 16:19:49 EST), with no lower date bound or release filter. Join `diagnostics d` to `turns t` on `t.id = d.turn_id`, filter `d.category IN ('instruction', 'instructionEnvelope', 'instructionFile', 'toolCatalogNames', 'prompt')`, and group `d.bytes` by Space, role, category, and stage. Derive Space from `t.context.spaceId` with registry chat fallback and role from `t.context.agentType` (`main` with no parent is interactive). For starting load, join `context_samples` to `turns` on turn ID, keep positive tokens, and select `ROW_NUMBER() OVER (PARTITION BY t.chat ORDER BY cs.at ASC) = 1` within that filtered set. Group those samples by Space, role, and harness. Earliest retained samples can include resumed chats.

#### Laptop — `diagnostics` Bytes by `(Space, Role, Category)`

| Space | Role | `instruction` (per entry, P50 / Max) | `instructionEnvelope` (N / Min / P50 / Mean / Max B) | `instructionFile` (`availableOnDisk` / `requestedRead` B) | `toolCatalogNames` (P50 / Max B) | `prompt` (P50 / Max B) |
| --- | --- | ---: | --- | --- | ---: | ---: |
| `mast` | `interactive(main)` | 1,160 / 1,986 (n=25) | n=12 · 1,408 / **2,775** / 3,147 / 8,791 | — | 2,063 / 3,635 | 116 / 24,237 |
| `mast` | `orchestrator` | 1,160 / 1,986 (n=172) | n=72 · 3,175 / **3,533** / 4,096 / 8,791 | — | 2,991 / 3,529 | 229 / 8,424 |
| `mast` | `worker` | 779 / 1,986 (n=1,653) | n=516 · 1,408 / **3,500** / 3,374 / 8,791 | `requestedRead` n=6: P50 1,276 (`mast-ui-render`), Max 5,598 (project skill) | 2,991 / 3,564 | 1,474 / 18,867 |
| `mast` | `title-generator` | — | — | — | 0 / 0 | 942 / 3,585 |
| `Laptop A` | `interactive(main)` | 1,725 / 1,898 (n=110) | n=26 · 999 / **7,702** / 6,412 / 7,702 | `availableOnDisk` n=68: **6,911** (`AGENTS.md`) | 1,971 / 2,260 | 108 / 13,278 |
| `Laptop A` | `orchestrator` | 1,725 / 1,898 (n=45) | n=9 · 7,699 / **7,702** / 7,701 / 7,702 | `availableOnDisk` n=18: **6,911**; `requestedRead` n=2: 11,932 | 0 / 0 | 357 / 3,851 |
| `Laptop A` | `worker` | 1,725 / 1,898 (n=135) | n=27 · 7,699 / **7,702** / 7,701 / 7,702 | `availableOnDisk` n=54: **6,911**; `requestedRead` n=7: P50 11,932 | 0 / 1,977 | 2,031 / 6,527 |
| `Laptop A` | `title-generator` | — | — | — | 0 / 0 | 1,055 / 4,749 |
| `Projectless` | `interactive(main)` | — | — | — | 2,341 / 2,608 | 93 / 269 |

*(Spaces `Laptop B` and `Laptop baseline` have 0 recorded `diagnostics` rows.)*

#### Desktop — `diagnostics` Bytes by `(Space, Role, Category)`

| Space | Role | `instruction` (P50 / Max) | `instructionEnvelope` (N / P50 / Max B) | `toolCatalogNames` (P50 / Max B) | `prompt` (P50 / Max B) |
| --- | --- | ---: | --- | ---: | ---: |
| `mast` | `interactive(main)` | 1,721 / 1,721 (n=2) | n=2 · 2,346 / 2,346 *(builtin Manager role)* | 2,353 / 2,655 | 1,528 / 37,305 |
| `mast` | `orchestrator` | 1,721 / 1,721 (n=2) | n=2 · 2,346 / 2,346 *(builtin Manager role)* | 2,379 / 2,430 | 479 / 3,143 |
| `mast` | `worker` | — | — | 2,353 / 2,620 | 1,038 / 7,581 |
| `mast` | `title-generator` | — | — | 0 / 0 | 1,320 / 1,954 |
| `Desktop A` | `interactive(main)` | — | — | 2,771 / 2,771 | 1,720 / 2,635 |
| `Desktop B` | `interactive(main)` | — | — | 2,341 / 2,341 | 41 / 72 |
| `Projectless` | `interactive(main)` | — | — | 2,341 / 2,341 | 249 / 249 |

*(Space `Desktop baseline` has 0 recorded `diagnostics` rows.)*

#### Earliest `context_samples` per Chat (Observed Fresh-Chat Starting Load in Mast)

| Host | Space | Role | Claude Code (Chats / P50 tok) | Codex (Chats / P50 tok) | Antigravity (Chats / P50 tok) |
| --- | --- | --- | --- | --- | --- |
| Laptop | `mast` | `worker` | 283 / **26,565** (min 22,459, max 32,830) | 61 / **20,821** | 33 / **30,582** |
| Laptop | `mast` | `orchestrator` | 14 / **27,768** | 2 / **20,045** | 3 / **31,953** |
| Laptop | `mast` | `interactive(main)` | 19 / **36,924** *(includes resumed long chats)* | 2 / **22,400** | 7 / **34,252** |
| Laptop | `Laptop A` | `worker` | 10 / **28,570** | 4 / **25,659** | 7 / **29,974** |
| Laptop | `Laptop A` | `interactive(main)` | 8 / **27,857** | 3 / **24,343** | 2 / **30,360** |
| Laptop | `Projectless` | `interactive(main)` | 1 / **22,507** | — | — |
| Desktop | `mast` | `worker` | 12 / **23,465** | — | — |
| Desktop | `mast` | `interactive(main)` | 53 / **24,974** | 24 / **16,614** | — |
| Desktop | `Desktop A` | `interactive(main)` | 5 / **24,495** | — | — |
| Desktop | `Desktop B` | `interactive(main)` | 1 / **49,875** | — | — |
| Desktop | `Projectless` | `interactive(main)` | 1 / **22,684** | — | — |

### 1.5 Live `claude -p` Probe per Space (Standalone Baseline Without Mast Launch Injection)

Command run once per Space on each host: `claude -p "Reply with OK." --output-format stream-json --verbose --no-session-persistence --max-turns 1` (model: `claude-sonnet-5-5`; laptop CLI `2.1.329`, desktop CLI `2.1.332`).

| Host | Space | Total Input Tokens | Delta vs Host Baseline | Tools | Skills | Agents | MCP Servers Loaded | Auto-Memory and Repo Instruction Bytes |
| --- | --- | ---: | ---: | ---: | --- | ---: | --- | --- |
| Laptop | `Laptop baseline` *(baseline)* | **19,839** | 0 | 36 | 30 | 6 | 1 | 0 B |
| Laptop | `Projectless` | **19,866** | +27 | 36 | 30 | 6 | 1 | 0 B |
| Laptop | `Laptop B` | **20,105** | +266 | 36 | 30 | 6 | 1 | 0 B |
| Laptop | `mast` | **21,663** | **+1,824** | 36 | 31 | 6 | 1 | 3,317 B memory |
| Laptop | `Laptop A` | **23,442** | **+3,603** | 36 | 31 | 7 | 1 | 252 B memory + 6,911 B repo instructions |
| Desktop | `Desktop baseline` *(baseline)* | **19,356** | 0 | 24 | 31 | 6 | 0 | 0 B |
| Desktop | `Desktop A` | **19,376** | +20 | 24 | 31 | 6 | 0 | 0 B |
| Desktop | `Desktop B` | **19,658** | +302 | 24 | 31 | 6 | 0 | 0 B |
| Desktop | `Projectless` | **19,678** | +322 | 24 | 31 | 6 | 0 | 0 B |
| Desktop | `mast` | **22,000** | **+2,644** | 32 | 32 | 6 | 4 | 355 B memory |

**Notable probe observations:**
- Every Claude Code 2.1.329/2.1.332 session loads 4 built-in plugins including **`cc-plugin-agents-md@builtin`**, which auto-loads root `AGENTS.md` alongside `CLAUDE.md` (making §3's `.mast/AGENTS.md` negative test critical).
- Comparing laptop `mast` (21,663 tok standalone) with Mast-launched Claude workers (P50 26,565 tok in `context_samples`), the observed difference is ~4.9k tokens (Work Outline envelope ~0.9k–2.2k tok + `mast-agent` MCP tool schemas ~2.7k–4.0k tok).

---

## 2. Draft `.mast/AGENTS.md` for `mast` Space & Token-Budget Verification

Using plan defaults (path `.mast/AGENTS.md`, comment tag line `<!-- mast: roles=... tiers=... priority=... [variant=...] [paths=...] -->`, `mast` Space only), we consolidated all active rules from `mast`'s Work Outline entries, `MEMORY.md`, and repo docs into **18 tagged sections** (16 unique headings, including 2 `short`/`full` variant pairs, 3 path-scoped subsystem sections, and 1 `priority=low` crate map). The full draft is in **Appendix A** (13,157 bytes / 3,290 Mast-estimated tokens untrimmed).

### 2.1 Section Inventory

| Section Heading | `roles` | `tiers` | `priority` | `variant` | `paths` | Bytes | Mast Tok (`ceil(B/4)`) |
| --- | --- | --- | --- | --- | --- | ---: | ---: |
| Mast Space Instructions | `worker,verifier,reviewer,coordinator,lead,manager` | `1,2,3` | `high` | — | — | 283 | 71 |
| Crate Map and Repo Layout | `worker,verifier,reviewer,coordinator,lead` | `2,3` | `low` | — | — | 773 | 194 |
| Git, Branches, and Commits *(short)* | `worker,verifier,coordinator,lead` | `1` | `high` | `short` | — | 455 | 114 |
| Git, Branches, and Commits *(full)* | `worker,verifier,reviewer,coordinator,lead` | `2,3` | `high` | `full` | — | 756 | 189 |
| Desktop Cargo Build Slots and Disk Safety *(short)* | `worker,verifier` | `1` | `high` | `short` | — | 716 | 179 |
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
| Coordination, Dispatch, Quota, and Handoff | `coordinator,lead,manager` | `2,3` | `high` | — | — | 1,444 | 361 |
| Manager Status Record | `manager` | `2,3` | `high` | — | — | 523 | 131 |
| Title Generator | `title` | `1,2,3` | `high` | — | — | 115 | 29 |

### 2.2 Compiled Role Slices vs. Packet Caps

Use UTF-8 byte length rounded up after dividing by four, matching Mast's `estimate_tokens` in `crates/engine/src/context_slice.rs`. The word estimate is `ceil(len(rendered.split()) * 1.33)` in Python. To reproduce the count:

1. Extract Appendix A from the Markdown fence, preserving LF newlines. Split on lines starting with `# ` or `## `. Remove the first nonblank tag line below each heading and strip leading and trailing whitespace from each complete section, keeping its Markdown heading.
2. Keep sections matching role and tier, with `short` variants in Tier 1 and `full` in Tiers 2 and 3. For path-scoped sections require a match. The original estimator uses Python `fnmatch` in either direction or equal/ancestor path prefixes on segment boundaries after cutting each path at the first `*`, `?`, or `{` and removing trailing slashes. Sample owned paths are empty for generic, `crates/engine/src/rpc.rs` with `crates/proto/src/work_outline.rs` for engine/proto, and `crates/ui/src/settings.rs` for UI. The all-groups case combines engine/proto and UI.
3. Join the retained sections in file order with one LF. List unique dropped heading titles in first-rejected order, stripping the Markdown heading marks and excluding any title whose variant was kept. Append this exact Python expression when the dropped list is nonempty and `context_read_slice` is exposed:

   ```python
   "\n\n[Dropped sections available via context_read_slice agents:<heading>: " + ", ".join(dropped) + "]\n"
   ```

   Otherwise append one LF to a nonempty body. The default interactive profile delivers zero bytes. Title omits the footer.

On the original draft, this recipe yields **3,632–5,183 B (908–1,296 tokens)** for Tier 1 and **5,935–7,486 B (1,484–1,872 tokens)** for Tier 2. The table below uses the revised appendix. Headroom is the amount available for all other layers combined.

| Role | Tier | Owned-Paths Scenario | Kept / Dropped | Bytes | Mast Tok (`B/4`) | Word-Est Tok | Tier Cap | Headroom for Layers 1, 2, WO & 4 | Verdict |
| --- | :---: | --- | :---: | ---: | ---: | ---: | ---: | ---: | --- |
| `worker` | 1 | Generic (no path matches) | 7 / 9 | 3,692 | **923** | 724 | 3,000 | 2,077 (69%) | **PASS** |
| `worker` | 1 | `crates/engine/src/rpc.rs` + `proto/` | 9 / 7 | 4,435 | **1,109** | 848 | 3,000 | 1,891 (63%) | **PASS** |
| `worker` | 1 | `crates/ui/**` | 8 / 8 | 4,500 | **1,125** | 860 | 3,000 | 1,875 (62%) | **PASS** |
| `worker` | 1 | Worst-case (all 3 path groups) | 10 / 6 | 5,243 | **1,311** | 983 | 3,000 | 1,689 (56%) | **PASS** |
| `worker` | 2 | Generic (no path matches) | 9 / 7 | 6,002 | **1,501** | 1,107 | 6,000 | 4,499 (75%) | **PASS** |
| `worker` | 2 | `crates/engine/src/rpc.rs` + `proto/` | 11 / 5 | 6,745 | **1,687** | 1,231 | 6,000 | 4,313 (72%) | **PASS** |
| `worker` | 2 | `crates/ui/**` | 10 / 6 | 6,810 | **1,703** | 1,243 | 6,000 | 4,297 (72%) | **PASS** |
| `worker` | 2 | Worst-case (all 3 path groups) | 12 / 4 | 7,553 | **1,889** | 1,366 | 6,000 | 4,111 (69%) | **PASS** |
| `verifier` | 1 | Generic | 6 / 10 | 3,446 | **862** | 677 | 3,000 | 2,138 (71%) | **PASS** |
| `verifier` | 2 | `crates/ui/**` | 9 / 7 | 6,564 | **1,641** | 1,196 | 6,000 | 4,359 (73%) | **PASS** |
| `reviewer` | 2 | Generic | 7 / 9 | 4,348 | **1,087** | 765 | 6,000 | 4,913 (82%) | **PASS** |
| `reviewer` | 2 | Worst-case (all 3 path groups) | 10 / 6 | 5,899 | **1,475** | 1,025 | 6,000 | 4,525 (75%) | **PASS** |
| `reviewer` | 3 | `crates/engine/src/rpc.rs` + `proto/` | 8 / 8 | 4,724 | **1,181** | 810 | 6,000 | 4,819 (80%) | **PASS** |
| `coordinator` | 2 / 3 | Generic | 7 / 9 | 6,317 | **1,580** | 1,139 | 6,000 | 4,420 (74%) | **PASS** |
| `lead` | 2 | `crates/proto/**` | 8 / 8 | 6,826 | **1,707** | 1,221 | 6,000 | 4,293 (72%) | **PASS** |
| `manager` | 3 | Generic | 4 / 12 | 3,596 | **899** | 663 | 6,000 | 5,101 (85%) | **PASS** |
| `title` | 1 | Generic (footer suppressed) | 1 / 15 | 115 | **29** | 26 | 3,000 | 2,971 (99%) | **PASS** |
| `interactive` | 3 | C1 default (`deliver nothing extra`) | 0 / — | **0** | **0** | 0 | 6,000 | — | **C1 byte-identical** |

**Current baseline and deferred replacement scenario.** The laptop Mast worker Work Outline envelope had a P50 of 3,500 B and a maximum of 8,791 B. Adding 3,317 B of Claude project memory gives 6,817 B at P50 and 12,108 B at the observed maximum for these sources. The original 47%–70% Tier 1 reduction compared the generic profile to those two baseline points and assumed Work Outline retirement plus W9 L4 disabling worker auto-memory. W10 defers Work Outline retirement. Measure the combined profile, existing envelope, and harness-loaded instructions on equivalent launches before claiming any W10 net savings.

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

In an isolated temporary git repository containing `.mast/AGENTS.md` (with a unique sentinel instruction and **no** root `CLAUDE.md`/`AGENTS.md`), each of the three live-tested harnesses was sent a **~24,043–24,088 B** (~6,000-token) synthetic compiled envelope carrying distinct head and tail markers through Mast's exact delivery channel, with tool execution disabled or forbidden. Marker visibility and sentinel responses support delivery and non-load in this setup. The middle of the payload was unverified.

| Harness & Version | Test Method | Envelope Size | Delivery Markers Observed? | Sentinel Evidence | Measured Tokens / Evidence |
| --- | --- | ---: | :---: | :---: | --- |
| **Claude Code `2.1.329`** | `claude -p ... --append-system-prompt-file <24k> --system-prompt-snapshot off --tools ""` (`cc-plugin-agents-md@builtin` active) | 24,043 B | **YES** (`INV4_ENVELOPE_HEAD_3182, INV4_ENVELOPE_TAIL_9456`) | **NO** (`saw_dotmast: false`) | `total_input_tokens: 16,135`; rc=0 |
| **Codex `0.169.0`** | `codex app-server` JSON-RPC `thread/start {developerInstructions: <24k>}` + `turn/start` (3-way control: empty repo vs 6,662 B `.mast/AGENTS.md` without envelope vs with 24 KB envelope) | 24,088 B | **YES** (`BLUEBERRY MANGO` echoed verbatim) | **NO** (6,662 B `.mast/AGENTS.md` added **+2 tokens** and `PINEAPPLE` rule ignored) | `inputTokens`: 20,239 (empty) → 20,241 (`.mast/AGENTS.md`, no env) → 24,768 (+24 KB env) |
| **Antigravity ACP (`agy` `1.5.21`)** | `agy acp --dangerously-skip-permissions` JSON-RPC `session/new {_meta.antigravity.systemPrompt.append: <24k>}` + `session/prompt` | 24,043 B | **YES** (`INV4_ENVELOPE_HEAD_3182, INV4_ENVELOPE_TAIL_9456`) | **NO** (`saw_dotmast: false`) | `stopReason: end_turn`, `usage_update.used: 20,501 / 1,048,576` |

Hermes ACP is supplementary static evidence. Its loader (`prompt_builder.py` and `coding_context.py`) checks recognized instruction filenames along the git-root-to-working-directory chain, which would exclude `.mast/AGENTS.md` in the probe layout. Mast's ACP `FirstTurnPrompt` cap is 256 KiB.

Cursor's adapter statically supports a 64 KiB `FirstTurnPrompt` and `repin_prefix` on `summary-completed`. Cursor was uninstalled on both hosts, so runtime delivery and non-load remain open.

### 3.3 Ancillary Check: Claude Code Symlink Deduplication

Because `Laptop A` symlinks `CLAUDE.md -> AGENTS.md` (6,911 B) and Claude Code 2.1.329 enables `cc-plugin-agents-md@builtin`, we tested whether Claude Code double-loads symlinked pairs in a clean temp repo (`--tools ""`):
- `AGENTS.md` only (~6.7 KB): **10,866** input tokens.
- `AGENTS.md` + symlink `CLAUDE.md -> AGENTS.md`: **10,902** input tokens (+36 tokens — filename metadata only).

The +36-token change supports deduplication in this setup. The separate +3,337-token difference between the two Spaces includes repo instructions, project extensions, memory, and Git context.

---

## 4. Concrete Recommendations & Gotchas for W10 Implementation

1. **Versioned profile files (W10-D).** Replace the `.mast/` rule at `.gitignore:16` with the following rules. Ignoring the parent directory prevents Git from applying exceptions to files beneath it.

   ```gitignore
   /.mast/*
   !/.mast/AGENTS.md
   !/.mast/context.toml
   ```

2. **Envelope v2 budgets (W10-A).** Preserve `DirectivesSection` and `canonical_revision_hash_v2`. V2 directives sit outside the 9,000-character Work Outline entry cap (`MAX_EFFECTIVE_INSTRUCTION_CHARS`) and inside the serialized revision-body limit (`MAX_REVISION_BODY_UTF16_UNITS`). Account for the compiled profile separately from the entry cap and check the combined rendered bytes against the harness ceiling.
3. **Dropped-headings index (W10-A).** Omit the footer whenever the profile lacks `context_read_slice`, including the title role.
4. **Worktree lookup (W10-A).** Read `.mast/{AGENTS.md,context.toml}` from the worktree root first, then fall back to the Space root.
5. **Migration measurement.** Work Outline retirement is deferred beyond W10. Measure the profile together with the existing Work Outline envelope and harness-loaded instructions before claiming net savings. A later replacement scenario can test Work Outline cleanup and W9 L4 auto-memory changes.
6. **Cursor runtime gate.** Run the delivery and non-load smoke check on a host with the Cursor SDK installed.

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
- Keep commits scoped to owned paths. Reviewers are exempt from commit and push instructions. Other roles push the tested branch and report exact `{testedSha, evidence}` in `report_to_parent`.

## Desktop Cargo Build Slots and Disk Safety
<!-- mast: roles=worker,verifier tiers=1 priority=high variant=short -->
- Never run `cargo` on the laptop; run all Cargo builds/tests on `desktop` via `build_enqueue` (or `scripts/remote-cargo.sh start --admit` for manual slot runs).
- Check free space (`ssh desktop 'df -Pk /home | tail -1'`) before heavy jobs; aim for ~50 GiB free and hold new Cargo work below 15 GiB.
- Each desktop slot (`a`–`d` laptop; `e`/`f` MacBook `--owner macbook`) owns one worktree and `~/Work/mast-target-<slot>`; never share a target dir or kill another job. Incremental only on slot `a`. Max 2 heavy jobs in `a`–`d` and 1 in `e`/`f`, started at load < 24 and >= 12 GB RAM available.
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
- **One chat per item:** start fresh autonomous worker chats (`newChat: true`, `autoApprove: true`) and archive finished workers. Never interrupt a running chat to switch models; restart stuck-in-Ask chats (>10 min) in Auto.
- **Worker model selection (D-8).** Start v0.3.1 workers on the Space/project role model settings without naming a model until Mast automatic model routing is enabled.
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
