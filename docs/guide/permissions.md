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
| `Read(src/**)`, `Edit(//abs/dir/**)`, `Write(~/notes/*)` | File reads, edits or writes under a path, as in Claude |

### Compound commands

Mast splits a command at `&&`, `||`, `;`, `|` and new lines, and every part needs
its own allow rule (or one of [Mast's defaults](#masts-default-rules)). It also
looks inside a `sh -c '…'`, `bash -lc '…'` or `zsh -c '…'` wrapper and past
leading variables such as `LANG=C` or `NO_COLOR=1`. Quoted text is taken
literally, so `rg -n 'fn (a|b)' src` is one `rg` command. Discarding output
(`2>/dev/null`, `>/dev/null`, `2>&1`) is fine; a redirect that writes a file
(`>`, `>>`) makes the part ask.

A compound command always asks when one of its parts runs an interpreter or
shell (`python3`, `node`, `bash`, …), `sudo`, a recursive `rm`, `git push`,
`git commit` or `git reset`, or a network tool such as `curl`, `wget` or
`ssh`, whatever the rules say. So `ls && python3 x.py` asks even with an allow
rule for `python3`.

A command Mast can't read exactly, such as one with `$(…)`, backquotes,
unquoted globs or variables, always asks. Commands that use `sudo` or a
recursive `rm`, and anything that names `~/.mast/settings.json`, always ask, whatever
the rules say. A command that contains a deny or ask rule's words with options
in between, like `git -C repo push` against `Bash(git push:*)`, asks too.

### File rules

`Read(…)`, `Edit(…)` and `Write(…)` rules match Claude's file tools and
Codex's file changes and file permission requests. The path works as in
Claude: `//abs/path/**` is absolute, `~/dir/**` is under your home, and any
other path is relative to the chat's working directory (`*.md` matches at any
depth). A bare `Read`, `Edit` or `Write` covers every path. `Read` covers
reads, `Edit` covers edits, writes and deletes, and `Write` covers writes.
Every path in a request needs a rule for what the request does to that path:
when a Codex request reads one path and writes another, the read path needs a
`Read` rule and the written path an `Edit` or `Write` rule, and a deny for
either path refuses the whole request. Reads inside the chat's workspace are a
[default](#masts-default-rules); writes outside it always ask unless a rule
allows them. For that default Mast resolves symlinks and `..` first, so a link
inside the workspace that points outside it asks, and so does a path Mast
can't resolve (a dangling link, or `..` after a directory that doesn't exist).

Other rules with arguments, such as `WebFetch(domain:…)`, aren't checked by
Mast. The settings page lists them. If one is a deny or ask rule, every
request for that tool asks, so the rule is never skipped.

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
so `rg foo | wc -l` and `ps aux | grep cargo` run without asking but
`ls && curl x` asks.

| Default rule | What it allows | What still asks |
|---|---|---|
| `mcp__mast-agent` | Every tool on `mast-agent`, the MCP server Mast gives each chat, matched by its exact name. Its tools act only through Mast, under that chat's own permissions (Codex already approves `mast-agent` the same way). | `mast-local` and `mast-desktop`, your own `mast mcp` entries, which aren't tied to one chat; look-alike names, such as `mast_agent` in a project's `.mcp.json`, a connector called "Mast Agent" or a plugin's `mast-agent` |
| `Bash(ls:*)`, `Bash(cat:*)`, `Bash(head:*)`, `Bash(tail:*)`, `Bash(wc:*)`, `Bash(ps:*)`, `Bash(grep:*)` | These programs with any arguments | |
| `Bash(rg:*)` | ripgrep | `--pre`, which runs a program on each file, and `--hostname-bin`, which runs a program for hyperlinks |
| `Bash(find:*)` | find | `-exec`, `-execdir`, `-ok`, `-okdir`, `-delete`, `-fprint`, `-fprint0`, `-fprintf`, `-fls` |
| `Bash(sed -n:*)` | `sed -n` with print-only scripts such as `10,20p` or `5p;9p`, then file names | Any other script (`w`, `e`, `s///`), `-i` and other options |
| `Bash(git status:*)`, `Bash(git log:*)`, `Bash(git diff:*)`, `Bash(git show:*)` | These git commands, where the git config sets none of the program keys below | `--output` (writes a file), `--ext-diff`, `--show-signature` and a `%G` signature placeholder in `--format` or `--pretty`; options before the subcommand, like `git -C repo status` |
| `Bash(git rev-parse:*)`, `Bash(git ls-files:*)`, `Bash(git merge-base:*)`, `Bash(git rev-list:*)`, `Bash(git describe:*)`, `Bash(git blame:*)`, `Bash(git shortlog:*)`, `Bash(git worktree list:*)`, `Bash(git stash list:*)` | These read-only git commands, with the same config check | Options before the subcommand |
| `Bash(git cat-file:*)`, `Bash(git grep:*)` | Reading objects and searching tracked files | `--textconv` and `--filters`; `git grep -O` / `--open-files-in-pager` |
| `Bash(git remote:*)`, `Bash(git tag -l:*)` | Listing remotes (`-v`) and tags | Any argument that adds, removes or renames a remote or creates or deletes a tag |
| `Bash(git branch:*)` | Listing branches: no arguments, or `-a`, `-r`, `-l`, `-v`, `-vv`, `--all`, `--remotes`, `--list`, `--verbose`, `--show-current`, `--color`, `--no-color`, `--sort=`, `--format=`, `--contains=`, `--no-contains=`, `--merged=`, `--no-merged=`, `--points-at=` | A branch name (creates a branch), `-d`, `-D`, `-m`, `-c` and every other option; a `%(signature…)` atom in `--format` |
| `Bash(sort:*)`, `Bash(cut:*)`, `Bash(tr:*)`, `Bash(nl:*)`, `Bash(jq:*)`, `Bash(date:*)`, `Bash(echo:*)`, `Bash(printf:*)`, `Bash(pwd:*)`, `Bash(which:*)`, `Bash(basename:*)`, `Bash(dirname:*)`, `Bash(realpath:*)`, `Bash(readlink:*)`, `Bash(stat:*)`, `Bash(file:*)`, `Bash(du:*)`, `Bash(df:*)`, `Bash(diff:*)` | These text and file-information programs | `sort -o`/`--output`/`--compress-program`/`-T`/`--temporary-directory`; `uniq`, whose second file is its output; `date -s`/`--set`; `file -C`/`--compile` |
| `Bash(cd:*)` | Changing directory inside a compound command | Git defaults after it (see below) |
| `Read(<workspace>/**)` | File reads inside the chat's working directory and the other worktrees of the same repository | Reads elsewhere; every edit, write and delete |
| `Bash(gh run view:*)`, `Bash(gh run list:*)` | Reading GitHub Actions runs, on the default host or another repository given as `-R owner/repo` | `-R`/`--repo` naming another host (`host/owner/repo` or a URL), `GH_HOST=…`, `gh run view --web`, and every other `gh` command |
| `Bash(aws * describe-*)`, `Bash(aws * get-*)` | `aws <service> describe-…` and `aws <service> get-…` with `--option value` arguments | A bare word that isn't an option's value (an output file), including one after a flag that takes no value such as `--debug`, `--dry-run` or any `--no-…` flag, and a bare `--`; `--outfile`; every `get-`/`describe-` operation that saves an output file (any whose aws-cli model returns a blob), such as `get-object`, `get-export`, `get-sdk`, `get-job-output`, `get-media`, `get-thing-shadow`, `get-configuration`, `get-function`, `get-map-tile`, `get-style-descriptor` and `describe-input-device-thumbnail`, named in any service; `--endpoint-url` (sends the request to any host) and `--ca-bundle`; known operations that return a secret or credential: `secretsmanager get-secret-value`; `ssm get-parameter`, `get-parameters`, `get-parameters-by-path` and `get-parameter-history`; `ecr get-login-password` and `get-authorization-token`; `ecr-public get-login-password`; `sts get-session-token` and `get-federation-token`; `sso get-role-credentials`; `redshift get-cluster-credentials` and `get-cluster-credentials-with-iam`; `redshift-serverless get-credentials`; `cognito-identity get-credentials-for-identity`; `codeartifact get-authorization-token`; `eks get-token`; `lightsail get-instance-access-details`; `ec2 get-password-data`; `gamelift get-instance-access`. The list isn't exhaustive, so a `get-…` operation not on it can still return a secret; and global options before the service |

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
command. For a compound command Mast suggests a rule only when one rule is
enough, counting the rules you already have and the defaults in the
command's directory: `cargo metadata | jq .packages` offers
`Bash(cargo metadata:*)`, since `jq` is already a default. A command inside a
`bash -c '…'` wrapper gets the rule for the command itself. Shells,
interpreters and wrappers like `env` or `xargs` get no suggestion, and
neither does a compound that could never be allowed (see
[Compound commands](#compound-commands)). A file request suggests a rule for
its directory, such as `Edit(//home/me/project/src/**)`, but never for `/`
or your home directory. To allow something wider or narrower, edit the file.
Mast checks the rule you save together with your other rules, in the
directory the request was decided in, so a relative rule such as
`Write(notes/**)` is accepted when it covers the request.
Remove rules from **Settings → Agents → Permission rules** or from the file.

## Read-only chats

A read-only chat (a reviewer, a read-only Manager or Lead) can't edit or
write files, but it can run read-only shell commands without asking, using
the same check as above: `ls`, `cat`, `head`, `tail`, `grep`, `rg`, `find`
(without `-delete` or `-exec`), `sed -n`, `wc`, `diff`, `stat`, `ps`, `env`,
the read-only git commands and the other read-only defaults, joined with `|`, `&&`, `||` or `;`. Anything else, including a
redirect that writes a file, `git fetch` (the repository's config chooses
the programs a fetch runs: the remote's upload-pack, credential helper,
askpass and hooks) and `cargo metadata` (the repository's cargo config and
toolchain file choose the rustc it runs) and the network-backed defaults `gh`
and `aws` (they run outside the provider's sandbox), is refused with a message naming the command and the
read-only sandbox, whatever the approval mode. This applies to Claude's Bash,
Codex's command approvals and `run_command`. A deny rule still wins for
Claude and `run_command`, and a Claude chat in Rules mode still asks about a
read-only command that no rule or default covers, such as `env`. Codex file
changes and permission requests in a read-only run are refused.

An option that makes a read-only program write or run something, such as
`sort --output` or `git grep --open-files-in-pager`, is blocked in every
spelling git, aws and the GNU tools accept, including a shortened one such as
`sort --out=FILE` or `aws --endpoint=URL`, and a short option inside a
cluster such as `git grep -nO'cmd'`.

## Providers

| Agent | What Rules mode checks |
|---|---|
| Claude | Every tool call Claude's own settings don't already allow: commands, MCP tools, other tools. Claude's own allow list still applies inside Claude. |
| Codex | MCP tool calls, commands that ask to leave the sandbox (network access, for example), file changes and file permission requests, which Mast checks against `Read`/`Edit`/`Write` rules (a new file is a write, a change an edit, a move deletes its source and writes its target, a removal a delete). Commands inside the workspace sandbox run without asking, as in Ask mode. |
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
default rules allow and refuses the rest. In a read-only chat, and for a
read-only Manager or a Lead, it runs only [read-only commands](#read-only-chats).
`whoami` tells the agent which applies to its chat in its `runCommand` field.
