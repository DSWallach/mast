# Permission rules

The approval chip under the composer has three modes:

- **Ask**: the agent asks before risky actions, as it always has.
- **Rules**: requests that your rules allow run without asking, requests your
  rules deny are refused, and everything else asks you.
- **Auto**: the agent never asks.

Rules mode is the default for new and imported scheduled tasks.

Changing the mode of a running chat takes effect at once for Claude: Mast
switches the running process, and any approval already waiting is answered Yes
when the chat becomes Auto. Read-only chats are never answered this way. For
Codex, requests that ask for approval are answered the same way, but the
process keeps its own approval policy until the next turn.

## The rules file

Rules live in `~/.mast/settings.json`. The format is the `permissions` block of
Claude Code's `settings.json`, so you can copy your Claude rules across:

```json
{
  "permissions": {
    "allow": [
      "Bash(/Users/me/bin/gh_read:*)",
      "Bash(git log:*)",
      "mcp__claude_ai_Notion__notion-update-page"
    ],
    "deny": ["Bash(git push:*)"],
    "ask": []
  }
}
```

Mast reads the file again whenever it changes. A file that isn't valid JSON is
reported in **Settings → Agents → Permission rules**, and every request asks
until you fix it.

A deny rule beats an ask rule, and an ask rule beats an allow rule.

| Rule | Matches |
|---|---|
| `Bash(git log:*)` | Commands that start with these words |
| `Bash(npm test)` | Exactly this command |
| `Bash(git diff * main)` | `*` matches any text |
| `mcp__notion__notion-fetch` | One MCP tool |
| `mcp__notion` or `mcp__notion__*` | Every tool on that server |
| `WebSearch` | A tool by name |

Mast splits a command at `&&`, `||`, `;`, `|` and new lines, and every part needs
its own allow rule. A command Mast can't read exactly, such as one with `$(…)`,
backquotes, redirects or variables, always asks. Commands that use `sudo` or a
recursive `rm`, and anything that names `~/.mast/settings.json`, always ask, whatever
the rules say. A command that contains a deny or ask rule's words with options
in between, like `git -C repo push` against `Bash(git push:*)`, asks too.

Rules with arguments other than `Bash(…)`, such as `Edit(src/**)` or
`WebFetch(domain:…)`, aren't checked by Mast. The settings page lists them. If
one is a deny or ask rule, every request for that tool asks, so the rule is
never skipped.

A chat in Rules mode can't start a child chat that's laxer than Rules: the
child gets Rules unless it's Auto, and only an Auto parent can start an Auto child.
A Manager's worker started without an explicit config inherits the Manager's mode.

### MCP server names

The same server can have a different name in each agent. Mast treats
`claude_ai_Notion`, `plugin_engineering_notion` and `notion` as the same server.
For a name it can't match, such as a connector ID, add an alias:

```json
{ "mcpServerAliases": { "82b0abf1-2c4c-44f2-8e55-b5ebc287f415": "notion" } }
```

### Allow every tool from one MCP server

`mcp__<server>` (or `mcp__<server>__*`) allows every tool the server offers,
for connectors you trust as a whole, such as `mcp__notion`, `mcp__slack`,
`mcp__linear`, `mcp__github` or `mcp__claude_ai_Google_Calendar`. The server
name matches across providers (see [MCP server names](#mcp-server-names)). A
deny or ask rule on one of its tools, like `mcp__notion__notion-delete-page`,
still wins. When Rules mode asks about an MCP tool, it offers **Always allow**
for that one tool and **Always allow** for the whole server.

## Mast's default rules

In Rules mode Mast also allows a small read-only set without asking, as if
these rules were in your file. Your own rules come first: a deny or ask rule
that covers a request beats a default, and the hard stops above still apply.
Every part of a compound command still needs a rule or a default of its own,
so `rg foo | wc -l` runs without asking but `ls && curl x` asks.

| Default rule | What it allows | What still asks |
|---|---|---|
| `mcp__mast-agent` | Every tool on `mast-agent`, the MCP server Mast gives each chat, matched by its exact name. Its tools act only through Mast, under that chat's own permissions (Codex already approves `mast-agent` the same way). | `mast-local` and `mast-desktop`, your own `mast mcp` entries, which aren't tied to one chat; look-alike names, such as `mast_agent` in a project's `.mcp.json`, a connector called "Mast Agent" or a plugin's `mast-agent` |
| `Bash(ls:*)`, `Bash(cat:*)`, `Bash(head:*)`, `Bash(tail:*)`, `Bash(wc:*)`, `Bash(ps:*)`, `Bash(grep:*)` | These programs with any arguments | |
| `Bash(rg:*)` | ripgrep | `--pre`, which runs a program on each file, and `--hostname-bin`, which runs a program for hyperlinks |
| `Bash(find:*)` | find | `-exec`, `-execdir`, `-ok`, `-okdir`, `-delete`, `-fprint`, `-fprint0`, `-fprintf`, `-fls` |
| `Bash(sed -n:*)` | `sed -n` with print-only scripts such as `10,20p` or `5p;9p`, then file names | Any other script (`w`, `e`, `s///`), `-i` and other options |
| `Bash(git status:*)`, `Bash(git log:*)`, `Bash(git diff:*)`, `Bash(git show:*)` | These git commands, where the git config sets none of the program keys below | `--output` (writes a file), `--ext-diff`, `--show-signature` and a `%G` signature placeholder in `--format` or `--pretty`; options before the subcommand, like `git -C repo status` |
| `Bash(git branch:*)` | Listing branches: no arguments, or `-a`, `-r`, `-l`, `-v`, `-vv`, `--all`, `--remotes`, `--list`, `--verbose`, `--show-current`, `--color`, `--no-color`, `--sort=`, `--format=`, `--contains=`, `--no-contains=`, `--merged=`, `--no-merged=`, `--points-at=` | A branch name (creates a branch), `-d`, `-D`, `-m`, `-c` and every other option; a `%(signature…)` atom in `--format` |
| `Bash(gh run view:*)`, `Bash(gh run list:*)` | Reading GitHub Actions runs, on the default host or another repository given as `-R owner/repo` | `-R`/`--repo` naming another host (`host/owner/repo` or a URL), `GH_HOST=…`, `gh run view --web`, and every other `gh` command |
| `Bash(aws * describe-*)`, `Bash(aws * get-*)` | `aws <service> describe-…` and `aws <service> get-…` with `--option value` arguments | A bare word that isn't an option's value (an output file), including one after a flag that takes no value such as `--debug`, `--dry-run` or any `--no-…` flag; `--outfile`; operations that save an output file, such as `get-object`, `get-export`, `get-sdk`, `get-introspection-schema`, `get-job-output`, `get-snapshot-block`, `get-package-version-asset`, `get-media` and `get-clip`; `--endpoint-url` (sends the request to any host) and `--ca-bundle`; known operations that return a secret or credential: `secretsmanager get-secret-value`; `ssm get-parameter`, `get-parameters`, `get-parameters-by-path` and `get-parameter-history`; `ecr get-login-password` and `get-authorization-token`; `ecr-public get-login-password`; `sts get-session-token` and `get-federation-token`; `sso get-role-credentials`; `redshift get-cluster-credentials` and `get-cluster-credentials-with-iam`; `redshift-serverless get-credentials`; `cognito-identity get-credentials-for-identity`; `codeartifact get-authorization-token`; `eks get-token`; `lightsail get-instance-access-details`; `ec2 get-password-data`; `gamelift get-instance-access`. The list isn't exhaustive, so a `get-…` operation not on it can still return a secret; and global options before the service |

Git can run programs named in its config even for these read-only commands:
`git status` runs `core.fsmonitor`, `git status` and `git diff` run filter
drivers, `git diff` runs `diff.external` without `--ext-diff`, `diff`, `log`
and `show` run diff drivers' `command` and `textconv`, and signatures run
`gpg.program`; with a terminal (as under Codex), git runs its pager. In a
partial clone, `git show` or `git diff` of a missing object fetches it, which
runs the remote's transport. So before a git default applies, Mast reads the
effective git config (system, global, the repository's own and its includes) where the
command runs: the directory the agent reports for the command (Codex), else
the chat's working directory, or `run_command`'s `cwd`. The git defaults ask
when:

- any of `core.fsmonitor`, `diff.external`, `diff.<driver>.command`,
  `diff.<driver>.textconv`, `filter.<driver>.clean`,
  `filter.<driver>.process`, `core.pager`, `pager.<command>`, `gpg.program`,
  `gpg.<format>.program`, `log.showSignature`, `format.pretty` or
  `pretty.<name>` is set (`core.fsmonitor` and `log.showSignature` set to
  `false` don't count). The filters `git lfs install` writes
  (`git-lfs clean -- %f` and `git-lfs filter-process`) don't count either;
  any other `filter.lfs` command does. A configured pager such as `delta`
  makes the git defaults always ask;
- the repository is a partial clone or can reach a remote through a
  program: `extensions.partialClone`, `remote.<name>.promisor`,
  `core.sshCommand`, `core.gitProxy`, `protocol.allow` or
  `protocol.<name>.allow` is set;
- the repository has submodules (a `.gitmodules` file or `submodule.*`
  config), because `git status` reads each submodule's own config;
- the repository has an executable `post-index-change` hook, which
  `git status` and `git diff` run when they refresh the index, or
  `core.hooksPath` is set;
- the config can't be read.

Claude's shell would keep `cd` between commands without reporting where it
is, so Mast starts a Claude chat in Rules mode with
`CLAUDE_BASH_MAINTAIN_PROJECT_WORKING_DIR=1`: every Bash command starts in
the chat's working directory, where Mast reads the config. Ask and Auto
chats start without it, and Mast never replaces a value you set yourself.
With `mastDefaultAllows: false` a Rules-mode Claude chat still starts with
it; that's harmless, since no defaults apply.
A Claude run that started without it (in Ask or Auto mode and then switched
to Rules, or with your own value turned off) gets no git defaults until it
restarts. The git defaults also never apply after a `cd`, `pushd` or `popd`
in the same command, so `cd x && git status` asks even with an allow rule
for `cd`. An allow rule of your own, like `Bash(git status:*)`, still
applies whatever the config says and after a `cd`.

The program has to be named bare: `ls`, not `./ls` or `/tmp/ls`. Mast never
seeds interpreters or shells, `sudo`, `rm`, `git push` or other writing git
commands, network tools such as `curl` or `wget`, or `docker`.

Requests a default allows don't create a Permission friction report; the chat's
approval history records them as allowed by `<rule> (Mast default)`.

The defaults are built into Mast and apply to every Space. To turn them off,
add `"mastDefaultAllows": false` to `~/.mast/settings.json`:

```json
{ "mastDefaultAllows": false, "permissions": { "allow": [] } }
```

The defaults apply in Rules mode only. Ask mode asks for everything, and
Auto mode never asks.

## Always allow

In Rules mode, a prompt that Mast can turn into a rule offers **Always allow:
`<rule>`** next to Yes and No. Choosing it adds the rule to
`permissions.allow` and allows the request. If the file can't be written, the
request stays open and you see the error. Only you can choose Always allow;
agents answering through `respond_to_input` can't.

The suggested rule covers the program and its first subcommand, for example
`Bash(git log:*)`. When the second word is an option, it covers only that exact
command. Shells, interpreters and wrappers like `env` or `xargs` get no
suggestion. To allow something wider or narrower, edit the file. Remove
rules from **Settings → Agents → Permission rules** or from the file.

## After a restart

A question an agent is waiting on survives a Mast restart or crash. When the
engine comes back, the same card is open again in the chat and in Needs You,
and the chat waits on it: the turn is not sent again behind it.

- **Answering it** starts the chat's next turn with your answer and a note that
  the engine restarted, because the request the agent was waiting on did not
  run. After **Yes** to a Yes/No approval, the agent can make the same call
  once more without being asked again: the same command in the same directory,
  or the same permission request, within 30 minutes. That pass is used once,
  is kept only in memory, and never covers a different call. Your deny rules
  still win over it.
- **Questions too old to show again** are closed with "This request expired".
  That happens when the question was asked more than 12 hours before the
  restart, or the chat was archived, handed off or is a scheduled run. If the
  turn is resumed, its prompt starts with a note naming the cancelled request,
  so the agent can ask again. If not, a worker's Manager or Lead is woken with
  the same news.
- **Stopping the chat** closes its questions for good; they don't come back
  after a restart. A card shown again after a restart that the chat moves past
  with a newer turn is closed as unanswered.
- An agent answering a shown-again card with `respond_to_input` works the same
  way, and an autonomous worker's approval deadline still declines it.

## Providers

| Agent | What Rules mode checks |
|---|---|
| Claude | Every tool call Claude's own settings don't already allow: commands, MCP tools, other tools. Claude's own allow list still applies inside Claude. |
| Codex | MCP tool calls, and commands that ask to leave the sandbox (network access, for example). Commands inside the workspace sandbox run without asking, as in Ask mode. |
| ACP agents | Commands sent with their full text in `rawInput.command`, and MCP tools named in Gemini CLI's `_meta["gemini-cli"].mcp`. Mast answers with the agent's allow-once option, so no grant is stored in the agent; if the agent offers no allow-once option, the request is cancelled. Mast also stops choosing the agent's no-prompt mode. |
| OpenCode | Shell commands (OpenCode 1.x, which sends the full command), and MCP tools with an exact `mcp__server__tool` rule. OpenCode 2.x shell requests always ask, because they don't include the full command. |
| Cursor | Not supported: Cursor doesn't send permission requests to Mast. |

When the chat belongs to a Space, every request Mast allows or denies by one of
your rules is recorded as a Permission friction report naming the rule, so you
can review what an unattended run did. Requests allowed only by
[Mast's default rules](#masts-default-rules) are not.

## run_command

Mast's own `run_command` tool never asks. In an Ask chat it refuses every
command, because the command would need your approval; agents run commands in
their own shell there instead. In a Rules chat it runs what your rules or Mast's
default rules allow and refuses the rest. `whoami` tells the agent which applies
to its chat in its `runCommand` field.
