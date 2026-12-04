# Import Agents Files

Mast starts each harness with only its own context. It doesn't read `CLAUDE.md`, `AGENTS.md` or a harness's settings files (see [What each harness reads](harnesses.md)). **Import Agents Files** brings what those files say into Mast once, as proposals you approve.

## What it reads

It reads only the device you run it on.

| Source | Becomes |
| --- | --- |
| `~/.claude/CLAUDE.md`, `~/.codex/AGENTS.md`, `~/.gemini/GEMINI.md` | Mast-global instruction proposals |
| A Space's `CLAUDE.md`, `.claude/CLAUDE.md`, `AGENTS.md`, and nested `CLAUDE.md` / `AGENTS.md` | Space instruction proposals for that Space |
| A Space's `.claude/rules/*.md` | Directive proposals |
| Claude memory notes for a Space's folder (not `MEMORY.md`) | Directive proposals |
| `~/.claude/skills/*` | Skill proposals |
| `hooks` in `~/.claude/settings.json` | Hook proposals |

The walk for nested files skips hidden and git-ignored folders. Only Spaces hosted on this device are read.

A Space's own skills (`.claude/skills/*`) and hooks (`.claude/settings.json`) are skipped for now. Mast's skills and hooks apply in every Space, so importing one repository's hook would run it everywhere. The import lists each one it skipped, with the note "skipped: project-level hook/skill, pending a decision".

## How it runs

1. Choose a Space on this device and run **Import Agents Files**. Mast splits every file into clauses: one per top-level list item or paragraph. Headings (including a title underlined with `===` or `---`), frontmatter and comments are left out, and a code block stays with the clause before it. A memory note is one clause: its text without its frontmatter. A skill folder is one clause. Each command hook is one clause, even when several share one event and matcher.
2. If any clause is new, Mast adds an "Import agents files" item to that Space and starts a worker chat on it. The worker condenses each clause into a short, standing rule and proposes it. It cites the file, the line range and the clause's content hash. Its only Mast tool is the one that proposes. When every clause is proposed, Mast completes the item and the worker stops.

   One run is live per device at a time. Clicking **Import Agents Files** twice, retrying it, or running it from another Space while a run is going returns that run, not a second item and worker; the result counts the clauses that run was given, and any new clauses it does not cover as queued for the next run. Once the run's chat has ended (finished, failed or archived, or never started a turn within 10 minutes), the next click closes that run and starts a new one.
3. You review the proposals:
   - Instruction proposals appear under **Proposed instructions**.
   - Directive proposals appear on the Space's **Directive changes** card. Each is a focus, task or decision; the worker picks decision when unsure. It never proposes an override.
   - Skill and hook proposals appear in the import review.

Nothing takes effect until you approve it. A proposal that would put its level over budget is flagged, not refused. You can shorten it or make room before you approve it.

## Running it again

- Only clauses whose content changed are proposed again. If nothing changed, no worker is started.
- A clause you rejected is never proposed again, while its text stays the same.
- If Mast's record of past proposals can't be read, Mast refuses to import rather than overwrite it, and keeps a `.bak` copy beside it. Fix or remove the file, then run the import again.
- If you approved a clause and its file has changed since, the clause shows as **source changed**. Mast keeps its copy of what you approved. The new text is proposed as a new clause.
- A skill or hook you imported before is updated in place when you approve its new version. Your **Enabled**, **Harnesses** and **Devices** choices are kept. (This is the current policy, pending confirmation.)

## Not yet

- The settings button and the review card for skills and hooks arrive with the UI overhaul.
- Directive proposals don't yet carry a suggested kind from the classifier; the worker chooses.
