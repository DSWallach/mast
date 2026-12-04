# What each harness reads

Mast gives a harness its instructions through Mast's own channel: the Work Outline envelope, Space and Mast-wide instructions, and directives. A harness's own agents files (`CLAUDE.md`, `AGENTS.md`, `GEMINI.md`, rules folders) and its auto-memory are not part of that. Mast turns them off wherever the harness's CLI allows it. To bring the content of those files into Mast, use **Import Agents Files** in Mast settings.

| Harness | Agents files and memory on a Mast run | Work Outline warning |
| --- | --- | --- |
| Claude Code | None. No `CLAUDE.md`, `CLAUDE.local.md`, `.claude/rules`, user, project or local `settings.json`, or auto-memory. Mast passes its own settings instead. | No |
| Codex | None. No project `AGENTS.md`, no `AGENTS.md` from the account home (`~/.codex` or the account's home), and no memories. | No |
| Antigravity | `AGENTS.md` and `GEMINI.md` from the worktree. `agy` has no switch to turn them off. | Yes |
| OpenCode | `AGENTS.md` and opencode's own config. Mast turns off its fallback to `~/.claude/CLAUDE.md` and `.claude/skills`. | Yes |
| Cursor | `.cursor/rules` and `AGENTS.md`. | Yes |
| Devin, Grok, Hermes, Pi (ACP) | Whatever the agent loads itself. | Yes |

A Work Outline chat on a harness marked **Yes** shows the warning *This harness has no Mast instruction channel*. The chat still runs, but the model may also follow the harness's own files.

Title runs (the short run that names a chat) are unchanged.

## Codex account-home AGENTS.md

Codex has no setting that stops it reading `AGENTS.md` from its home. When the home has one, or has skills or prompts of your own, or you have skills in your Mast config, Mast runs Codex in its own copy of the home under `~/.mast/codex-homes/`. That copy links to every entry of the real home except `AGENTS.md`, `AGENTS.override.md`, `skills/` and `prompts/`; its own `skills/` holds the skills from your Mast config. Your login, config, sessions and history stay in the real home, and resuming a thread works as before. Mast never changes the real home.

If Codex creates a new top-level entry during a Mast run, that entry stays in Mast's copy. If Codex replaces a file by writing a new copy (its config, for example), Mast's copy keeps that file until the real home's file has the same content again, and Mast logs a warning meanwhile.

If your Codex sign-in is kept in the system keyring (`cli_auth_credentials_store = "keyring"` in `config.toml`, or `"auto"` with no `auth.json`), Mast runs Codex in the real home instead, because Codex finds keyring sign-ins by the home's path. Codex then still reads the home's `AGENTS.md`, skills and prompts, and your Mast skills do not reach it. Mast logs a warning when this happens. To get Mast's behaviour, sign Codex in with file storage.

## Existing Claude memory notes

Memory notes Claude Code already wrote stay on disk under `~/.claude/projects/<project>/memory/`. Mast chats stop reading them. Import Agents Files offers them as directives.

## Context profile settings

A context profile's `settings_sources` and `memory_index` can no longer turn Claude Code settings files or auto-memory back on for a Mast run. Codex likewise ignores `memory_index = "on"`. Mast logs these settings and ignores them. See [Context profiles](context-profiles.md).
