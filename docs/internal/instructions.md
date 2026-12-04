# Instructions

## Harness context

D-90 and D-103: a harness Mast starts gets only Mast's managed context. Every adapter declares `Harness::reads_native_agent_files()`. The static table is `mast_harness::declared_reads_native_agent_files`, for clients with no adapter at hand. `native_context_warning(harness)` returns the D-101 text ("This harness has no Mast instruction channel") when a harness either reads native files or has no declared instruction channel. Clients show it on Work Outline chats. The UI chip is drawn in the new design (D-105), not here.

### Claude Code (`crates/harness/src/claude`)

Every non-title run, whatever the context profile or `claude_worker_setting_sources` says:

- `--setting-sources ""`: no user, project or local settings, so no `CLAUDE.md`, `CLAUDE.local.md` or `.claude/rules`.
- `CLAUDE_CODE_DISABLE_AUTO_MEMORY=1`, set after the worker env scrub.
- `--settings` with Mast's JSON: `attribution: {commit: "", pr: ""}`, `autoMemoryEnabled: false`, plus PreCompact hooks and per-run options. T8 adds imported hooks here.

`context_profile::apply` logs and ignores a non-empty `settings_sources` and `memory_index = true`. `claude_worker_setting_sources` only gates the `claude_launch_settings` diagnostic, which now always reads `user=off,memory=off`. Title runs keep their own argv: `--setting-sources ""` already, and no Mast settings.

**F-13 (Claude Code 2.1.336, 2026-12-03).** Live canary run in a throwaway git repo with `--tools ""`. Tokens sat in `CLAUDE.md`, `CLAUDE.local.md`, `.claude/rules/canary.md` and the project's `memory/MEMORY.md`.

| Launch | Seen by the model |
| --- | --- |
| default sources | all four tokens |
| `--setting-sources ""` only | memory token only |
| `--setting-sources ""` + `autoMemoryEnabled: false` | none |
| `--setting-sources ""` + `CLAUDE_CODE_DISABLE_AUTO_MEMORY=1` | none |

An empty `--setting-sources` stops the `CLAUDE.md` family but not auto-memory. Mast sets both memory switches.

### Codex (`crates/harness/src/codex`)

Every non-title `thread/start`, and so every resume (which re-sends the start params), carries `config.project_doc_max_bytes = 0` and `config.features.memories = false`. A profile's `memory_index = true` is logged and ignored.

**F-13 (codex-cli 0.169.0).** Canary run with `codex exec`. `project_doc_max_bytes=0` drops the project `AGENTS.md`. `$CODEX_HOME/AGENTS.md` is still delivered, and no config key or flag stops it. An empty or whitespace `AGENTS.override.md` falls through to `AGENTS.md`. Run through a shadow home without the file, the same canary saw nothing, while the real home still delivered it.

**Shadow home (`codex/shadow_home.rs`).** A non-title launch resolves the effective home: the managed account home, else `CODEX_HOME`, else `~/.codex`. It shadows that home when the home has a non-empty `AGENTS.override.md` or `AGENTS.md`, or already has a shadow. The shadow is `$MAST_DATA_DIR/codex-homes/<sha256(canonical home)[..16]>` (`~/.mast/codex-homes` by default). Each launch syncs it, and the child gets `CODEX_HOME` = shadow, set after the worker env scrub.

- Every real entry except the two agents files is symlinked in.
- Links whose real entry has gone or moved are removed, and so is any agents file in the shadow.
- An entry the shadow owns (one Codex created during a run while the real home lacked it) is kept, never replaced.

Checked live on 0.169: `auth.json` is rewritten in place through the link. SQLite resolves a linked database, so its WAL and SHM files stay beside the real file. Sessions and rollouts go through the linked `sessions/`. Mast never writes into the real home. Once a home has a shadow it keeps using it, so a thread started through the shadow always resumes through it. If the shadow can't be prepared (non-Unix, or an I/O error), the run falls back to the real home and logs that the file will be delivered.

### Antigravity, OpenCode, Cursor, ACP agents

All declare `reads_native_agent_files = true`.

- `agy` 1.5.23 read worktree `AGENTS.md` and `GEMINI.md` in a canary run, and neither its flags nor its `--settings` keys turn them off.
- `opencode serve` gets `OPENCODE_DISABLE_CLAUDE_CODE=1`, which stops the `~/.claude` fallback. It has no switch for `AGENTS.md`.
- Cursor, Devin, Grok, Hermes and Pi document no switch.

The Cursor and ACP instruction channel is a separate item.

### Tests

`cargo nextest run --workspace -E 'test(native_agent_files) | test(worker_settings)'` selects:

- the Claude and Codex canaries (`tests/claude.rs`, `tests/codex.rs`). Tokens in worktree and account-home agents files and memory notes must not reach the fake CLI's argv, env or first requests.
- the Codex shadow-home canary and resume-through-shadow tests.
- the Codex floor, home-file and shadow-sync unit tests.
- the per-adapter declaration tests and the OpenCode env test.
- the Claude profile-cannot-widen test.
