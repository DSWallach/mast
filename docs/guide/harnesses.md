# What each harness reads

Mast gives a harness its instructions through Mast's own channel: the Work Outline envelope, Space and Mast-wide instructions, and directives. A harness's own agents files (`CLAUDE.md`, `AGENTS.md`, `GEMINI.md`, rules folders) and its auto-memory are not part of that. Mast turns them off wherever the harness's CLI allows it. To bring the content of those files into Mast, use **Import Agents Files** in Mast settings.

| Harness | Agents files and memory on a Mast run | Work Outline warning |
| --- | --- | --- |
| Claude Code | None. No `CLAUDE.md`, `CLAUDE.local.md`, `.claude/rules`, user, project or local `settings.json`, or auto-memory. Mast passes its own settings instead. | No |
| Codex | No project `AGENTS.md` and no memories. Codex has no switch for `AGENTS.md` in the account home (`~/.codex` or the account's home). Mast logs it when one is present, but Codex still gives it to the model. | No |
| Antigravity | `AGENTS.md` and `GEMINI.md` from the worktree. `agy` has no switch to turn them off. | Yes |
| OpenCode | `AGENTS.md` and opencode's own config. Mast turns off its fallback to `~/.claude/CLAUDE.md` and `.claude/skills`. | Yes |
| Cursor | `.cursor/rules` and `AGENTS.md`. | Yes |
| Devin, Grok, Hermes, Pi (ACP) | Whatever the agent loads itself. | Yes |

A Work Outline chat on a harness marked **Yes** shows the warning *This harness has no Mast instruction channel*. The chat still runs, but the model may also follow the harness's own files.

Title runs (the short run that names a chat) are unchanged.

## Existing Claude memory notes

Memory notes Claude Code already wrote stay on disk under `~/.claude/projects/<project>/memory/`. Mast chats stop reading them. Import Agents Files offers them as directives.

## Context profile settings

A context profile's `settings_sources` and `memory_index` can no longer turn Claude Code settings files or auto-memory back on for a Mast run. Codex likewise ignores `memory_index = "on"`. Mast logs these settings and ignores them. See [Context profiles](context-profiles.md).
