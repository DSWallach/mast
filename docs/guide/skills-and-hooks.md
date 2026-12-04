# Skills and hooks

Your skills and hooks live in your Mast config, not in a harness's own folders. They sync to every paired device with the rest of your config. Mast hands them to each chat it launches through the harness's own mechanism. Mast itself runs no hooks; the harness does.

Mast runs harnesses without their settings files (see [What each harness reads](harnesses.md)). So a skill or hook that sits only in `~/.claude/` no longer reaches a Mast chat. Bring it in with **Import Agents Files** in Mast settings, or add it there by hand.

## Which launches get them

- **Skills** reach every launch on a harness the skill's **Harnesses** list includes (default: every harness that supports skills). A disabled or archived skill is left out, and so is one whose files are still syncing to this device. The next launch picks it up once the sync finishes.
- **Hooks** reach a launch only on a device their **Devices** list includes, and only on a harness their **Harnesses** list includes. A new or imported hook runs only on the device that created it. Add your other devices by hand when you want it there too.
- Turning a hook off takes it out of the next launch. A chat that is already running keeps the hooks it started with until its next launch.
- Chats in a Space and chats outside one get them alike. Title runs (the short run that names a chat) get neither.

## By harness

| Harness | Skills | Hooks |
| --- | --- | --- |
| Claude Code | Yes, as the Mast plugin: a skill named `release-notes` shows as `/mast:release-notes`. | Yes, in Mast's own settings for the run. |
| Codex | Yes, in the `skills/` folder of Mast's copy of the Codex home (see [What each harness reads](harnesses.md)). | Not yet: Codex has no hooks. |
| Antigravity, OpenCode, Cursor, ACP agents | Not yet | Not yet |

If a skill or hook names a harness from a **Not yet** cell in its **Harnesses** list, Mast skips it on that harness and logs *not supported on \<harness\>*. With **Harnesses** set to *all*, it applies only where the table says Yes and is skipped silently elsewhere.

A skill name can use only letters, digits, `-`, `_` and `.`, up to 64 characters, and cannot start with `.`, because Mast writes it as a folder name.

## Codex details

- Mast writes your skills into the `skills/` folder of its own copy of the Codex home, beside the skills Codex installs there itself (`skills/.system`). If Codex already has a skill folder with the same name, Mast skips yours and logs a warning.
- The skills and prompts in your real Codex home (`~/.codex/skills`, `~/.codex/prompts`) do not reach a Mast chat, as with Claude Code. Import them, or add them in Mast settings. Codex also reads `~/.agents/skills`, which sits outside the Codex home, so Mast cannot hide it.
- When your Codex sign-in is kept in the system keyring, Mast cannot use its copy of the home, so your Mast skills do not reach Codex chats on that account (see [What each harness reads](harnesses.md)).

## Claude Code details

- Hook events use Mast's harness-neutral names (`preToolUse`, `postToolUse`, `userPromptSubmit`, `stop`, `sessionStart` and so on). Claude Code's own names (`PreToolUse`) work too. Mast skips a hook on an event Claude Code does not have, because one unknown event would make Claude Code ignore all of Mast's settings for the run.
- Your hooks run alongside Mast's own (the auto-compact hook on autonomous runs); neither replaces the other.
- Skills are written once per set of skills to a Mast-owned folder beside the agent-tools directory (`<profile>/agent-tools/user-skills/`), one folder per account home. Mast writes nothing into `~/.claude/`. A set no launch has used for 7 days is removed the next time a new set is written.
