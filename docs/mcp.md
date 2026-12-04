# Mast MCP server

`mast mcp` serves the Model Context Protocol on stdin/stdout and proxies every
tool into the running engine's localhost IPC (`ws://127.0.0.1:$MAST_IPC_PORT`,
default 27654) — the same `mast_rpc` surface the headed app and `mast sync`
dial. It is a subcommand of the `mast` binary: no Node runtime, no extra
install, a few MB resident.

Crate: `crates/mcp` (`mast-mcp`). The protocol layer is hand-rolled
(`initialize`, `ping`, `tools/list`, `tools/call`; newline-delimited JSON-RPC
2.0) — the repo already owns JSON-RPC framing for the Codex and ACP drivers and
the stdio tool-server subset is tiny, so no SDK dependency was taken.

Which tools a chat gets, and what it may do with them, depends on its role. See
[Roles](guide/roles.md) for the six project roles, the Space Manager and the
Mast Manager.

## Idempotency keys and argument errors

Every mutation takes an `idempotencyKey` (`idempotency_key` also works). It is
optional except for `work_outline_admin` (its key is bound to a bulk-change
confirmation), `hand_off_orchestrator` (a retry is matched on the caller's own
key) and the lookups `command_status` and `peer_command_status`. When a
mutation omits the key, Mast derives one: a hash of the tool name, the
canonicalised arguments (key order does not matter), the calling chat and the
turn (the Run). A retry of the same call in the same turn replays the first
result, while the same call in a later turn is a new change. An explicit key
always wins, and retrying with it stays idempotent across turns. Exceptions:

- `artifact_publish` also hashes the file's bytes, so publishing an edited file
  in the same turn adds a revision.
- `run_command` gets a fresh key for each call. The key is returned, so you can
  attach to the run with `command_status` or by repeating it.
- `work_queue_set`, `work_queue_pause` and `approved_build_control` also hash
  the current state of their target (the queued item, the project, the
  commit's approved build rows), and a waiting change in
  `work_outline_set_status` hashes the item's `updatedAt`. A retry against
  unchanged state replays, but place, remove, place in one turn places the
  item again.
- `build_enqueue` also hashes `cwd` and the commit checked out there, so a
  re-enqueue after a new commit is a new job.
- Tools that already derived a key from the state they change keep doing so:
  `work_outline_set_status` (a status change),
  `associate_current_chat`, `resolve_user_action_request`, external runs,
  `bind_chat_worktree`, and a Required Action with a `dedupeKey`.

An argument error (`agent-tools/invalid`, `artifact/invalid`,
`work-outline/invalid`, or a parse error such as `missing field`) ends with
the tool's usage: `Usage of <tool>:`, the `required:` and `optional:`
parameters, and a one-line `example:` call. Tools without a hand-written usage
entry get one built from their input schema. In the Compact catalog (forced
for Workers and Verifiers), which drops field descriptions and `anyOf`, each
tool description names its required fields (`Required: …`, `One of: a | b`).

## Identity

The engine injects this server into Claude Code, Codex and Cursor Runs of Chats that
belong to a project under the server name `mast-agent` (Claude: `--mcp-config
<owner-only file>`, tools surface as `mcp__mast-agent__<tool>`; Codex: per-thread
`mcp_servers.mast-agent.*` config overrides; Cursor: the SDK's `mcpServers`
option). The distinct name keeps it from
colliding with a server the user configured themselves (for example a
terminal `mast mcp`). Old saved transcripts that mention
`mcp__zeron-agent__<tool>` still render. The token and port reach the child
solely as `MAST_AGENT_TOKEN` and `MAST_IPC_PORT` (legacy `ZERON_*` environment
variables are ignored). It is launched with:

| Variable            | Meaning                                                     |
| ------------------- | ----------------------------------------------------------- |
| `MAST_IPC_PORT`    | Engine to proxy (default 27654).                            |
| `MAST_PEER_URL` / `MAST_PEER_TOKEN` | Legacy way to configure a peer MCP server. Prefer `mast mcp --peer NAME` for a pairing saved on this device. |
| `MAST_AGENT_TOKEN` | Engine-minted per-Run capability token (revoked at Run end). |

Child runs use the Compact schema profile across supported harnesses. Parentless
runs keep the usual profile, including Compact for Antigravity. The engine
resolves tool access separately. A child with a Worker launch role uses the
Worker catalog when its work item has no task spec. Reviewer or Verifier
launches use the Verifier catalog, and standing Manager and Lead roles retain
their orchestration catalogs.

To dispatch workers to a saved paired device, explicitly register a separate
stdio server in Claude Code or Codex. In both, set the command to your
installed Mast executable and the arguments to `["mcp", "--peer", "NAME"]`.
The paired server is read-only: it offers the read tools and `peer_fetch_branch`
within the pairing's remote scope, and no write tools. Writes to a paired device
go through the regular injected `mast-agent` server with a `peer` argument:
`peer_push_branch` and `create_chat` (with `peer: "NAME"`), `send_message` and
the other write tools. A chat that has been handed off is refused these calls.
A Verifier cannot use the `peer` argument: it is dropped from its catalog and
`call_normalized` refuses it.
When launching a runner, set `parent` to your local chat ID so reports and later
results can reach you. The same `mast-agent` server reads an owned runner's
engine-command result by run key with `peer_command_status`. See [Peer link](internal/peer-link.md).

Every tool call re-authenticates the token (`AgentAuthenticate`); the engine
answers with the Chat the token was minted for. `MAST_CHAT_ID` is no longer
read: no self-declared origin is trusted. With a token, every `send_message` is
prefixed with a `[Message from Mast chat <title> (<id8>) …]` line (directing the
recipient to reply with `report_to_parent` when the sender is its parent, and
`send_message` otherwise), the server
refuses to message its own chat, and the Work Outline agent tools
(`work_outline_*`, forwarded to `AgentToolCall`) are listed. The server
instructions and the create/resolve tool descriptions tell agents to raise
blocking decisions, approvals, or missing information with
`work_outline_create_user_action_request` (in addition to asking in chat),
resolve the request once the user answers (including a `Re: "…"` chat message
from Required Actions' Reply & resolve), and use the built-in quick question
prompt only for non-blocking clarifications; `work_outline_read_current` also
returns the item's open requests. The server instructions (`INSTRUCTIONS`
in `crates/mcp/src/jsonrpc.rs`) also tell agents to call `bind_chat_worktree`
right after `git worktree add`. Claude Code truncates server instructions at
about 2000 characters, so `INSTRUCTIONS` is held to 1900 (a test enforces it),
most important guidance first; detail that does not fit lives in the tool
descriptions. A token also scopes
the original tools to the token's Chat, project, and device.

For a `choose` Required Action, give each option an `id` and a `label`.
Supply `detail` to describe what choosing it would do. Set the optional
`recommended` boolean on one option to give it a Recommended badge and a
primary Choose button in desktop Mast. Older hosts ignore this flag and
may discard it when rewriting the options.

| Tool | With a token |
| --- | --- |
| `create_chat` | Takes `idempotency_key` (or `idempotencyKey`); in a Mast chat it is derived from the call, the chat and the turn when omitted. With `workItemId`, reuses a live chat on that item and sends the prompt with the composer's auto delivery (a running worker is steered, unlike an agent's plain `send_message` note); `newChat: true` forces a new chat; pass it for a reviewer or a second, parallel worker on the same item. The item must be the caller's, a descendant, or inside its project. A new item chat requires `prompt` and rejects `cwd` and `branch`; it uses the item's instructions and execution setup. If a project has a worker destination, it is used. Without `workItemId`, a prompt in such a project starts a worker on a new item there. A child has a sandbox no wider than the caller's. A Lead's own runs are always read-only, while its stored sandbox (never wider than the Manager's) caps the Workers it starts; a Lead whose stored sandbox is itself read-only may still start workers with workspace-write on any harness, Antigravity included. Auto still needs an Auto caller, and any other read-only caller is refused a wider child. A child uses Ask unless `autoApprove: true` is requested by a caller on Auto. If the requested sandbox cannot be enforced or an existing worker has a different explicitly requested sandbox or approval mode, the launch is refused. A fresh Auto worker that would inherit read-only must request that sandbox explicitly. Reuse and continuation keep the stored configuration. A Manager's worker started without an explicit config inherits the Manager's Auto and Rules modes. Optional `contextWindow` (`default`, or a size written `200k`, `250K`, `1m` or as a token count such as `200000`; every harness takes every spelling and stores the model's own choice id) must be one of the sizes `list_models` shows for the model; it is ignored when an existing chat is reused. A Codex worker started for a work item without it gets the Space's worker context window (200K; the Space's **Worker context window** setting overrides it, and **No cap** (stored as 0) removes it; see Space settings in `docs/work-outline.md`), dropped when the model's cached limit is lower. A Codex chat with no `model` is not clamped. A Claude worker, reviewer or role chat started for a work item without it starts at a 200k window; chats that are not work-item launches keep the model's window. Without `model`, a Claude Code worker started for a work item gets the Space's worker default model (`claude-sonnet-5-5` unless the Space chose another; passing `contextWindow` without `model` keeps Mast's `claude-opus-5-5`); an explicit `model` always wins. An explicit `accountId` (with `workItemId`) runs the chat on that managed account only when it is the caller's own pinned account for that harness; the engine refuses any other account and never falls back to the default login. A reusable chat is kept only when its own pin is that account; otherwise a fresh chat starts on it. Omitting `accountId` leaves reuse unchanged, and `accountId` without `workItemId` is refused. Pi, Grok, Devin, Hermes and opencode carry Work Outline instructions on the first prompt of a new session (instruction channel `FirstTurnPrompt`); a `/command` first turn that needs instructions is refused. A revision change on those harnesses needs the user's confirmed context reset (`FreshSession`): the transcript stays, and nothing is discarded automatically. The result names what was asked for (`requested`: harness and model) next to what runs (`harness`, `model`); when quota failover moved the launch to another provider it also has `failedOver: true` and a `failover` object (requested and actual harness and model, and the reason), and the chat row keeps the record. Reusing a key with different inputs is an error. Keys recorded before reuse began checking explicit posture still replay under their earlier fingerprint, and a reused worker is still checked against any explicit sandbox or approval mode the retry names. |
| `interrupt_chat`, `respond_to_input` | Only chats the caller created. On approval prompts, an agent caller may always answer `"No"`, while `"Yes"` requires caller `Auto` (`autoApprove` with a writable sandbox, never `read-only`) or caller `Rules` matching an enabled Space approval rule on the command; `"Always allow"` is always refused for agents. |
| `wait_for_turn`, `read_chat` | Chats the caller created, plus non-archived chats on items in its subtree or project; `read_chat` also reads the caller and recorded handoff predecessors in scope even after archiving. |
| `archive_chat` | Chats the caller created; eligible project workers can also be archived. Archiving also cancels the build jobs the chat waits on (a job another chat still waits on only drops this chat), unless a hand-off successor took over. |
| `send_message` | Chats the caller created or non-archived chats on items in its subtree or project; messaging your own parent via `send_message` is refused and directs you to `report_to_parent`. A non-child target cannot have a wider sandbox. An Ask chat can send a plain note to an Auto chat in the same nearest project using the default delivery or queue mode without waiting. Unknown argument fields now return an error. |
| `report_to_parent` | Needs a parent chat. Optional `completion` (`testedSha`, `evidence`, and optional `changelogFragmentPath`, `docDeltaPaths`, `artifactRefs`) starts one reviewer for the full diff against the integration base, ending at that commit. The pointers are listed in the reviewer's prompt. Each path must be repo-relative with no `..` (at most 16, 256 bytes each) and each artifact ref must be `mast-artifact:<id>`; an invalid one is dropped on its own and the commit and evidence still count. The reviewer cannot change the reviewed item's status or use final handback for that item. The reply gains `reviewDispatch`. Not combinable with `finalHandback`. |
| `hand_off_orchestrator` | Starts a successor on the same work item and transfers worker chats, including idle and archived workers. Use the same `idempotencyKey` to retry. Pass `autoApprove: true` only from an Auto chat. Omitting it keeps the source's approval settings. Pass `false` to turn off Auto. A delegated hand-off also requires the source chat to be on Auto when explicitly requesting Auto. |
| `list_chats` | Lists reachable chats in the caller’s Space by default, excluding archived chats. Use `project` to select a Space, `all_projects: true` to list across reachable Spaces, or `include_archived: true` to include reachable archived chats. `workers: true` also lists workers in project scope. Each summary includes `autoApprove` and the configured `contextWindow` option, or `null` when no window is configured. |
| `get_chat` | Reads a reachable chat’s metadata and status, including the same `autoApprove` and `contextWindow` fields. |
| `list_projects`, `list_devices` | Only the token's project / device. |
| `whoami`, `list_harnesses`, `list_models` | Unscoped (this device's capabilities). `whoami` accepts no target; the literal `whoami` as a `chat` argument of `read_chat` or `get_chat` names the caller's own chat, and a tool that cannot target the caller says so. `whoami`'s `workOutlineTools` and `artifactTools` list only the tools in the caller's role catalog, and a Worker's or Verifier's note does not mention `create_chat` or `mast_manage`. |
| `model_stats`, `refetch_pricing` | Unscoped, this profile's model-fit ledger and price cache; not offered to Workers or Verifiers. |

### Long commands: `run_command` / `command_status`

`run_command {command, cwd?, idempotencyKey?}` starts a long command (a test
suite, build or preview) on the engine and returns at once with the run's log
path (`<temp dir>/mast-command-runs-<device id>/<run>.log`). The calling chat ends its turn
instead of polling; when the command exits, the engine queues one message to
that chat with the exit code, the log path and, on failure, a short summary
(failure lines, then the last lines). The message id derives from the run, so a
retry, a repeated start call or a restart never wakes the chat twice. A repeat
call with the same key attaches to the run (a different command under the same
key is an error). Without a key, each call gets a fresh one, returned with the
run. `command_status {idempotencyKey}` returns `running`, `exited`
(with `exitCode`) or `interrupted`.

The command runs outside the agent's sandbox, so it is allowed only where the
harness would run it without asking: never from a read-only chat or an Ask-mode
chat; an auto-approve chat runs it (outside its sandbox level, like every allowed chat); a Rules chat runs it only when an allow
rule covers the command (outside the sandbox the harness would have used, so Rules mode gains full access for that command). A chat on a harness that never asks before running a command (Cursor: its SDK executes tools in-process with no approval step, so Ask mode and Rules mean nothing there) is treated like auto-approve: the command is no more than the chat's own shell could already run. Which harness counts is read from the live run the call comes from, falling back to the chat's stored config. A deny rule still wins for it, a read-only chat is still refused, and every harness that does ask (Claude Code, Codex, OpenCode and the ACP agents) is unchanged. Missing rules refuse. `cwd` must stay inside the chat's working directory. A chat may have at most four commands running; a fifth `run_command` is refused until one exits (a repeat of a running command's key still attaches to it).

To wait for a job on the Fedora desktop or the laptop, run the waiting call itself as the command: `run_command {command: "scripts/remote-cargo.sh wait <host> <name> 40"}` (or `ssh <host> ...`). The engine tracks that local process, so the chat ends its turn and is woken with the trimmed result (the helper's failure lines and tail) instead of blocking in the harness shell or polling. The exit codes of `remote-cargo.sh` and `ssh` mean something other than "the command failed", so when the command is the helper or `ssh` itself (no pipe, `&&` or other shell syntax) the wake and `command_status` add a `Note:`: `wait` exit 124 says the job is still running and the same wait should be started again under a new `idempotencyKey`, 125 says it died without a marker, 255 says ssh could not reach the host (the job may still be running), and so on. A wait longer than 60 minutes still wakes the chat but stops muting auto-continue after the first hour.

Output goes to the log through the engine, which caps it: at 16 MiB the log moves to `<run>.log.old` (replacing the earlier one) and a new `<run>.log` starts, so a run keeps at most about 32 MiB and the exit wake and `failureSummary` read the newest output. The files of a run are removed once nothing has touched them for seven days (at the next `run_command` or engine start), whether or not its wake was delivered, so a wake that can never be delivered is given up on after that; then `command_status` for its key reports no run. A run still executing, or whose recorded pid is still its wrapper shell, is never removed. In a local Space, `run_command` replays a recorded denial or launch error for seven days. While Approvals history retains the original decision, starting another attempt requires a new key. When both records expire, a new attempt with that key is authorized under the current settings.

If the engine restarts before the command finishes, the run is marked `interrupted` (no exit code is promised) and the chat gets one wake saying so (a run whose exit was recorded while the engine was down wakes with that result instead). The new engine also stops a command it finds still running: its process group gets SIGTERM, then SIGKILL after two seconds, but only when the recorded pid is still that run's wrapper shell. The command's output goes to the engine, so a command that writes after its engine has exited is stopped by SIGPIPE (a background process meant to outlive the engine does not survive that); a run recorded as exit 141 under a dead engine is reported as interrupted, not as a failure. A wake that fails is retried at the next engine start. An archived chat is never woken; its command still runs to the end. A chat that has handed its Manager role over (it has a successor, normally archived by the hand-off) is not the one to wake: its wake goes to the role's current holder along the committed hand-off chain, the same route a user's message takes, once (and not at all when that holder is archived), with a note naming the chat that started the command; a hand-off still completing is retried for about ten seconds, then at the next engine start; `command_status` still answers only the chat that started it, so the successor reads the log.
Wire compatibility: the tools are new names; an older `mast mcp` binary simply
does not list them.

While a chat has a `run_command` running, Mast sends it no auto-continue
nudges: its exit wake is coming, so it is waiting rather than stopped. The
command counts until its wake has been delivered (or has failed, which ends it
too; a failed wake is retried at the next start), and for at most 60 minutes
after it started. Nudges are decided when a turn ends, so a command that runs
longer still wakes the chat at its exit, but a turn that ends after the first
hour is no longer exempt. For work the engine cannot see (a harness background
build or a subagent), `await_background {reason, maxMinutes}` (1-60) does the
same. It ends at the chat's next turn, from a wake or any message, or when it
expires; a declaration made during a turn the engine has not yet noticed
beginning is kept, and expired ones are dropped as later declarations arrive.
The queue's Stalled rule still applies to a wait that never ends. Neither
signal survives an engine restart (a `run_command` wake does).

A worker whose single tool call stays open (a hung wait loop, an ssh that never returns) still shows as working, so no idle check sees it. The engine records when each call of a working chat opens and when its result arrives; once one has had no result for 20 minutes it queues a `longToolCall` wake event for the worker's Manager, once per call: "<worker> — a tool call has had no result for 21 min (shell command `...`); the chat still shows as working. It may be a long legitimate run: read_chat to look, interrupt_chat if it is stuck". The command text is shown with credentials redacted. It rides the next "Worker updates:" batch like any other event and follows only the chat's master wake switch. A repeat of the call's chip counts as output, an answered question or approval restarts the clock, and so does the host waking from sleep (a gap of more than 90 seconds between 30-second checks). A call that blocks by design (a subagent, the Todo list, `wait_for_turn`, `create_chat`, `send_message`, `respond_to_input`, by their Mast tool name or an ACP agent's title for them) is not tracked, and a call stays untold until at least one Manager has recorded it. The record is in memory only and is cleared when the turn ends or parks.

**Autonomous workers.** A worker is autonomous when it is a child chat (it has a `parentChatId`) and its work item's task spec sets `requiredReport: true`. Only autonomous workers get the rails below. A chat without a parent, including an interactive chat whose item has a task spec, and a child whose task does not require a report keep the behavior described above: no approval deadline, the usual wake holds, and auto-continue only when the Manager turns it on.

- **Approvals wake the Manager at once.** An approval prompt from an autonomous worker becomes a `workerAwaitingApproval` event: "<worker> — is waiting for approval: <command> — auto-declined in 10 min unless answered (respond_to_input, or Needs You)". It skips the batch window and the recent-activity hold. It still waits while the Manager is mid-turn (it goes out as soon as that turn ends), while a user message is queued, or while the user has a draft they touched in the last 5 minutes (at most 10 minutes). It follows the `awaitingInput` setting. When the worker runs in Ask mode, including a worker launched without `autoApprove`, the line adds "The worker runs in Ask mode: if this work is authorized, retry or relaunch it with autoApprove: true".
- **Approval deadline.** An unanswered approval is declined after the task spec's `approvalTimeoutSecs` (default 600; `0` turns the deadline off). The prompt is answered No, the approvals history records it as denied by `auto`, and the Manager gets "approval auto-declined: nobody answered it before its deadline". A request that was answered meanwhile, or whose run has ended, is left alone. A repeated signal for the same request keeps its first deadline. Host-administration prompts (`sudo`, `doas`, `pkexec`, `su`, `run0`, system package managers such as `dnf`, `rpm-ostree` and `apt`, user and group tools, and `systemctl` changes other than `--user`) are never declined. Their line says "host-admin prompt: only the user can answer it, so it is never auto-declined".
- **Stall wakes** (`workerStalled`, notify-only, master wake switch only). A worker that shows as working but has streamed nothing for 5 minutes gets one event per quiet stretch: "<worker> — shows as working but has streamed nothing for 5 min with no tool call, command or child chat running; it may be wedged". This needs no tool call open (including calls that block by design), no `run_command` or `await_background` wait, and no child chat in flight. Three identical consecutive errors from the same tool call raise one `workerStalled` event: "hit the same tool error 3 times in a row (<error>); it may be looping".
- **Per-kind long-call limits.** The `longToolCall` limit for an autonomous worker is 60 minutes for a build command (`cargo`, `remote-cargo.sh`, `make`, `ninja`, …), 20 minutes for other shell commands and ACP tools, and 4 minutes for an MCP, file, search or web tool. Other workers keep 20 minutes for every call.
- **Auto-continue is on** for an autonomous worker whose item is still open, with the usual three nudges, even when the Manager's own toggle is off. The Manager's master wake switch still turns it off. When the worker stops with its item open, the `autoContinueStopped` event goes out at once instead of after the routine hold of up to 30 minutes.
- **Scope flags.** At each turn end and at each `report_to_parent`, Mast compares the worker's worktree with the commit its turn started on (commits, edits and untracked files). Paths outside the task spec's `ownedPaths` are flagged in the next report the parent reads: "Scope: edited outside the task's ownedPaths (flagged, not reverted): <paths>". Each path is listed once; later reports name only paths found since. Nothing is reverted. Archiving the worker drops this state. A task with no `ownedPaths` flags nothing.
- **Lean launch tools.** An autonomous worker (a child chat with a required report) starts with Mast's core capabilities plus subagents (`shell`, `edit`, `search`, `mcp:mast-agent`, `subagents`) instead of its harness's full tool list. One shared policy decides this; each harness only translates it. A Space context profile that sets `capabilities` replaces the default (add `subagents` to keep them); the task spec's `extraTools` are added on top either way; `claudeRestrictTools: false` in the task spec opts the item out for every harness. Per harness:
  - **Claude Code:** `--tools Bash,Read,Edit,Write,Grep,Glob,ToolSearch,Agent`, saving startup tokens. `WebSearch`, `WebFetch`, `TodoWrite`, `NotebookEdit` and `Skill` are gone unless listed in `extraTools` (plain built-in names; `"default"`, empty and non-alphanumeric entries are ignored with a warning).
  - **Codex:** thread `config` flags: `features.shell_tool` on, `agents.enabled` on, `web_search` disabled, browser and computer use off. `extraTools` are Claude-native names and are logged once and ignored. Codex has no separate edit switch, so `edit` is not restricted.
  - **Antigravity and OpenCode:** no native tool allowlist, so the policy is not enforced. Mast logs that once at launch. Antigravity still gets the Compact MCP catalog and its declaration budget.
  Chats that are not autonomous, and title-only runs, are unchanged on every harness.

**First-response stall for ACP agents.** For every chat, not only autonomous workers, a Devin, Hermes, Pi or Antigravity turn errors out with "<agent> did not respond to the prompt at all (no wire activity for 45s)" when the agent sends no turn progress within 45 seconds of the prompt. Advertising commands or modes does not count as a response. Once the agent answers, the turn may run as long as it needs. Grok keeps its 30-second bound. To turn the bound off (for example, an agent that is legitimately slow to start on one machine), set `MAST_ACP_PROMPT_STALL_MS=0` in the engine's environment; any other value sets the bound in milliseconds.

**Token stamp on completion.** A `report_to_parent` with `completion`, from any worker, is stamped with the worker's totals from `token-usage.sqlite3` on its device, under the same billing rules as `chatTokenTotals`. The stamp is a last line of the report the parent reads: `Tokens: {"inputTokens":…,"cachedInputTokens":…,"outputTokens":…,"turns":…,"toolCalls":…}`. `inputTokens` includes cached reads, `cachedInputTokens` is the cache reads alone, `turns` counts measured turns and `toolCalls` counts recorded tool calls. A chat with no measured turn gets no line. The digest lines come after the 4 KB report cap, so a long report never loses them.

A project Manager can reach chats in its managed project, including archived chats where the action supports them; the grant does not extend to unrelated projects.

### Publishing a review: `review_publish`

`review_publish {target | prUrl + headSha, review}` validates a
`mast.review/v1` review against the merge-base diff and publishes it as the
chat's review artifact. Every argument error ends with the complete example
below, so the first refusal shows every field.

| Field | Shape |
| --- | --- |
| `target` | `{kind: "branch", checkoutPath or repo, baseSha or baseRef, headSha}` or `{kind: "pr", repo, number, baseSha, headSha}`. Instead of `target`, pass `prUrl` with `headSha` and `review.pr {repo, number, baseSha, headSha}`. |
| `review.schema` | `"mast.review/v1"` |
| `review.summary` | One string of 3 to 8 lines separated by `\n`. An array is refused (`invalid type: sequence, expected a string`). |
| `review.steps[]` | `{id, title, file, hunks: [{newStart, newEnd}], what, why, risk, riskNote, tags}`, all required; `risk` is `none`, `low`, `med` or `high`; `group` is optional. |
| `review.highlights[]` | `{kind, severity, text, anchor: {file, side: "left" or "right", startLine, endLine}}`; `kind` is `risk`, `missing-tests`, `behaviour-change`, `security`, `migration`, `perf` or `style`. |
| `review.questions[]` | Strings, or objects with `question` or `text`. |
| `review.suggestedComments[]` | `{anchor, body, severity}`, optional `id` and `suggestion`. Never posted by Mast. |
| `review.verdictHint` | Optional; never posted. |

```json
{"target": {"kind": "branch", "checkoutPath": "/abs/path/to/worktree", "baseSha": "<full base sha>", "headSha": "<full head sha>"},
 "review": {"schema": "mast.review/v1",
  "summary": "Adds range checks to the parser\nTests cover reversed and empty ranges\nOne risk: empty input",
  "steps": [{"id": "s1", "title": "Validate ranges", "file": "src/lib.rs", "hunks": [{"newStart": 10, "newEnd": 24}],
             "what": "Rejects reversed ranges", "why": "Reversed ranges panicked", "risk": "low",
             "riskNote": "Covered by new tests", "tags": ["validation"]}],
  "highlights": [{"kind": "risk", "severity": "med", "text": "Empty input still overflows",
                  "anchor": {"file": "src/lib.rs", "side": "right", "startLine": 12, "endLine": 14}}],
  "questions": ["Is the 4096 limit intended?"],
  "suggestedComments": [{"anchor": {"file": "src/lib.rs", "side": "right", "startLine": 13, "endLine": 13},
                         "body": "Use checked_add here", "severity": "low"}]}}
```

**What refuses a review.** Only structural problems: a missing or mistyped
field, a schema other than `mast.review/v1`, commits that do not resolve or a
head that does not match, a step hunk that is not a right-side hunk of the
diff (the error lists the valid hunks per file), and duplicate
suggested-comment ids. A review with no steps is accepted, and so is a step
with no hunks (binary and mode-only files have no text hunks).

**Anchors outside the diff.** A highlight or suggested-comment anchor never
refuses the review. One inside a hunk of its file and side is kept. One that
overlaps a hunk is clamped to it, and one within 3 lines of a hunk (the diff's
context width) is moved onto that hunk's nearest line. A reversed range is read
as the lines it names. Any other anchor (another file, no lines on that side,
such as the right side of a deleted file, or further away) is dropped from the published review. The reply then carries
`warnings`, one per moved or dropped anchor, such as
`review.highlights[2]: dropped anchor src/lib.rs:80-82 (right): it is 56 lines
from the nearest hunk. Valid right hunks in src/lib.rs: 10-24. It was left out
of the published review; republish with a corrected anchor to restore it.`
Republish to fix them. `warnings` is absent when every anchor was kept.

Steps do not depend on highlights: a step whose highlights were all dropped is
published without them, with its own hunks unchanged.

### Build queue: `build_*`

Six compact tools queue and follow builds on the shared build queue (`build_jobs`), so a chat does not run Cargo itself. Each schema is under 600 bytes. Workers and coordinator chats see all six. A Verifier sees only `build_list`, `build_status` and `build_log`, and cannot start, wait for or cancel a build; what it can read is [limited by how roles are assigned](#role-scoped-catalog-and-quota_status). The queue must be configured on the engine, otherwise every call fails with "build queue is unavailable: <reason>" (not configured, disabled, or what is wrong with the profile).

| Tool | Purpose | Scoping |
|---|---|---|
| `build_enqueue {argv, idempotencyKey?, cwd?, headSha?, host?, label?, wake?, integration?}` | Queue a job. Returns the job, its queue `position`, `replay`/`coalesced`, `approvalRequestId` and `matchedRule`. | Refused in a read-only chat, like `run_command`. `cwd` (relative paths start at the chat's directory) stays inside it. A retry with the same key returns the first job, even after a new commit (an omitted key is derived with the checked-out commit, so a keyless re-enqueue after a new commit is a new job); the same key with a different command fails with `operationConflict`. |
| `build_status {jobId}` | State, slot, exit code, summary and queue position. | A chat attached to the job (its owner or a coalesced waiter) in the same Space, or a Verifier on the owner's work item. |
| `build_list {activeOnly?, limit?}` | Jobs, newest first (default 50, at most 100). | The chat's own jobs in its Space. A Verifier also sees those of chats on its own work item. |
| `build_wait {jobId}` | Register the completion wake and return at once; end the turn and the engine wakes the chat. | Attached chats only. |
| `build_log {jobId, offset?, maxBytes?}` | A byte window of the job log (default 8 KiB, at most 64 KiB) and `nextOffset`. | As `build_status`. |
| `build_cancel {jobId}` | Cancel a queued or running job. | Attached chats only. A chat that shares another chat's job only leaves it (`detached: true`) and the job carries on; the owner, or the last chat waiting, cancels it. After leaving, a `build_enqueue` retry with the old key answers `{jobId, detached: true}`; use a new key to build again. |

Identical queued builds coalesce into one job only within a Space.

**Commands.** `argv` is run directly: no shell, no pipes or redirection. Only `cargo test|build|check|clippy`, `cargo nextest run|list`, `scripts/ui-preview.sh` and `scripts/ui-flow.sh` are accepted. A Space rule matches a command prefix, so Cargo flags come from a fixed list (package, target-selection, feature, profile and output flags, plus test-runner flags). `--config`, `--target-dir`, `-Z`, `-C` and any flag not on the list are refused. `--target` must be a triple, not a spec file, and `--manifest-path` must be a relative path that stays inside `cwd`. Symbolic links are checked only in the local `cwd` as it is at enqueue time; a remote build does not check them at `headSha`, so a link committed there can lead its manifest outside the slot checkout. After `--`, `build` and `check` take nothing, `clippy` takes only lint levels (`-D`, `-W`, `-A`, `-F`), and test arguments are free. Arguments containing control, bidirectional or invisible characters, Markdown link or comment syntax, or an artifact id are refused. `CARGO_TARGET_DIR` and `CARGO_INCREMENTAL` belong to the slot. These limits bound what a rule admits; they do not sandbox the build, which runs the tree's own build scripts and tests.

**What a remote build builds.** A remote host accepts only `cargo` commands and builds a commit: `headSha` defaults to the commit checked out in `cwd`, uncommitted changes are not built, and the commit must already be on the host. Rules are matched against the local `cwd`, but the remote build runs at the root of the slot checkout, at whatever `headSha` the call names (not necessarily the one checked out in `cwd`). A rule scoped to a directory therefore does not limit which commit or directory the host builds; relative paths such as `--manifest-path` start at that root.

**Approval.** The command text is matched against the Space's enabled `ApprovalRule`s with the same matcher as harness command prompts. A match queues the job at once and counts as a use of the rule: its `hitCount` and `lastUsedAt` advance. With no match the job waits in `awaiting_approval` and an Approve Required Action (`dedupeKey` `build:<jobId>`) is raised on the chat's work item. When the user approves it the job is queued; any other resolution cancels it. The engine's queue loop applies the answer within a few seconds. The card's title and body come from the job alone (the `label` is not shown). The body is a code block that always holds the whole command (the title is cut at 80 characters, marked `…`); an approval counts only while the card still shows exactly that. Only the user can record an approval, and a build card is never treated as a plan approval. The `build:` dedupe prefix is reserved for these cards. With no matching rule, `build_enqueue` is refused for a chat with no work item and for a command too long to show in full.

#### Turning the queue on

The queue is off until `<engine data dir>/build-queue.json` (`~/.mast/build-queue.json` for a normal install) enables it and describes one build host. Until then every `build_*` tool answers "build queue is unavailable: not configured" with the path to create; build with `scripts/remote-cargo.sh start --admit --checkout` meanwhile. The `host` argument of `build_enqueue` is that file's `host.id` (an unknown id is refused with the configured ids listed), not a device name from `list_devices`. Every `host` field is required and no host is ever assumed. The engine reads the file at startup.

```json
{
  "enabled": true,
  "checkout": "/home/me/Work/mast",
  "host": {
    "id": "desktop",
    "sshAlias": "desktop",
    "repo": "Work/mast",
    "checkoutPrefix": "Work/mast-wt-build-",
    "targetPrefix": "Work/mast-target-",
    "maxRunners": 3,
    "slots": [
      {"name": "a", "incremental": true},
      {"name": "b", "incremental": false},
      {"name": "c", "incremental": false}
    ],
    "startMode": "admit"
  }
}
```

`checkout` is an absolute path on the engine's machine; the queue runs its `scripts/remote-cargo.sh`. **Use a trusted checkout:** the engine runs that script as it is on disk each time, with your SSH access, without pinning a version. Do not point it at a checkout that agents edit or that tracks unreviewed branches. `sshAlias` must be an ssh alias (no `user@host` or address). `repo`, `checkoutPrefix` and `targetPrefix` are relative to the host's `$HOME`. `maxRunners` is at most the number of slots. `startMode` is `"admit"` (which requires the target prefix above), `"plain"` or `{"deviceSerial": "<serial>"}` (one runner).

**Shared hosts and lost connections.** No engine owns a host. The host's slot lock and slot job record, kept by `remote-cargo.sh`, are the only fence between devices: a slot checkout moves only inside `start`, while the slot is locked and idle. When the answer to a start is lost, the engine fences that attempt on the host before it queues the job again. See [the slot lock and dropped connections](internal/desktop-build-host.md#build-queue-the-slot-lock-is-the-only-cross-device-fence) for each case and its limits.

### Role-scoped catalog and `quota_status`

The tool catalog a chat sees depends on its live role. A Worker sees a short list
(its own reads, `report_to_parent`, `send_message`, user action requests, artifact
publishing, `review_publish`, friction, the `build_*` tools, `run_command`,
`command_status`, `await_background`, `directive_propose`, and `approved_build_verdict`). A Verifier (a reviewer or spec auditor)
sees a read-and-review list: chat and plan reads, `report_to_parent`,
`review_get`, `review_publish`, friction, `bind_chat_worktree`,
`command_status`, `await_background`, `build_list`, `build_status` and
`build_log`, and `approved_build_verdict` (a reviewer with this profile records
its verdict too). Deliberately, it cannot start commands (`run_command`) or builds,
start or message chats, publish artifacts, raise user action requests or change
the Work Outline.

Workers and Verifiers each get their own MCP server instructions, naming only
tools in their catalog (`WORKER_ROLE_PROMPT` and `VERIFIER_ROLE_PROMPT` in
`crates/proto/src/context_slice.rs`; a test checks every tool they name). Other
roles get the shared instructions.

A child chat's role is the narrower of the `launchRole` stored on the chat and
the `taskSpec` of the work item it is assigned to. Reviewers, spec audits and
their hand-off successors are Verifiers, so a reviewer that review dispatch
starts on a Worker's item gets the Verifier list. A stored `worker` never widens
a Reviewer item's role, and the first stored value wins. A Verifier reads builds
only for chats on the same item.

`create_chat` with `standingRole: "manager"` (Manager callers only) starts the
Manager of a project strictly inside the caller's own project, while that slot is
vacant. Make the item a project first with a `work_outline_admin` `project` or
`convert_to_project` step. The new Manager keeps the caller as its parent, so it
reports up with `report_to_parent` and the caller can message it. To put an
existing chat in the slot instead, send a `work_outline_admin` `adopt_manager`
step `{projectId, chatId}` in its own call; the chat may be one the caller
started. An admin chat cannot adopt a Manager at all: the call is refused and
the user does it from the project's Details tab.

Reparenting: `work_outline_admin` takes `reparent_chat {chatId, parentChatId|null}`
in its own call (never mixed with outline steps). A Manager may move chats
assigned inside its project under itself or another chat of the project; cycles,
archived chats and cross-Space moves are refused. An admin chat may reparent any
chat in its Space (the moved chat and the new parent must both be in the Space
the admin grant covers), but every such call opens an "Approve ownership change"
Required Action naming the Space and runs only after the user themself approves it
(`skipBulkConfirmation` does not apply, and an agent's resolve does not count).
The UI offers "Move under <Manager or Lead>" and "Detach from parent chat" on a
chat's menu, through the `ReparentChat` RPC (`chat-reparent-v1`); a refused move shows a
notice with the reason. Held Worker updates about a moved chat follow it to its
new parent; updates already delivered stay with the old one, and later reports
go to the new parent. A detached chat has no new parent, so updates still held
for it stay with the old parent (or move to the Manager or Lead its work item
routes to) and are delivered there; moving it under a parent later takes any
still held along. A Lead or Manager chat moves only under a Manager (or the
Manager moving it), never under a worker or a Lead. A Manager that adopts a
chat with `adopt_manager` becomes its parent. An adopted chat that was assigned
to another work item (a Worker's task) is moved to the project it now manages,
as a started Manager is. Lead-tier depth counts from the nearest Manager, so a
Manager with a Manager parent runs its own Manager → Lead → Worker tier.

`create_chat` takes an optional `role` of `verifier` or `reviewer`. It narrows the
child to the Verifier list, needs a `workItemId`, never goes with `standingRole`,
and always creates a separate chat. A `reviewer` child also takes the Reviewer
model defaults and quota reroute.

The engine applies both lists to every `AgentToolCall`, including the tools its
RPC surface dispatches itself; only the calls `mast-mcp` makes on its own while
serving a listed tool (`chat_project_scope_chats`, `chat_archive_info`,
`final_handback`) pass, and each authorizes itself. Tools that `mast-mcp` carries
out with other engine RPCs, such as `send_message`, `wait_for_turn` or
`interrupt_chat`, are held to a role only by `mast-mcp`'s catalog. `mast
agent-tool` calls that dispatcher without the catalog filter, so for those tools
the role lists do not apply to it; `mast-mcp`'s own reach rules still do. A
Manager or Lead sees the full catalog except the
user-only `mast_manage` and `admin` tools and the workflow-pack tools; a chat
with no role sees the ordinary catalog. The role is re-read from the engine on
each listing, so a hand-off or an archived scope changes what a chat sees without
a restart. Schemas are compact, and visibility never replaces the engine's own
authorization of a call.

### Directive ledger tools

Directives are the rules, decisions and preferences the user states, stored
once with an id (`D-n`), a source and a status (the model is in
`docs/internal/directives.md`). Leads, Managers and coordinators get three
tools; Workers get `directive_propose` only (their catalog has a token budget),
and the Verifier catalog gets none. `sourceExcerpt`, `expiresWhen` and
`rationale` are accepted but left out of the listed schema to keep it small. Only the user approves, edits,
rejects or retires a directive, so there is no review tool. For the same
reason `mast_manage` and the `admin` tool refuse `proposeDirective`,
`reviewDirectives`, `recordDirectiveCopy`, `recordDirectiveSetRevision`,
`expireDirective` and `setDirectiveAutoAccept` (the per-project rule that
stops a review card being raised for changes citing the user): an agent
cannot silence the card for its own proposals.

- `directive_propose {text, idempotencyKey, kind?, topic?, scope?,
  sourceMessageId?, sourceExcerpt?, supersedes?, coexists?, expiresWhen?,
  rationale?}` records one. `kind` is `rule` (default), `decision` or
  `preference`; `topic` is a lowercase slug such as `cargo.slots`; `scope` is
  `project` (default: the nearest project above the caller's item, else the
  item, else the Space root), `item` or `spaceRoot`. `sourceMessageId` cites the
  user's own message in the caller's chat: the engine checks it is a user-role
  message the human typed (not a relay or a Mast system message) and that it
  contains `sourceExcerpt` (default: its first 200 characters), and that
  those words state the directive's text, slots and quantities without
  widening its scope (no Space-root scope from a chat with a work item, no
  replacing a narrower or unrelated directive). A verified
  directive is in force at once (provisional) and confirms itself after 24
  hours; anything else is the agent's proposal, NOT in force until the user
  approves it, and lapses unreviewed after 7 days. A citation that fails the
  check is not an error: the reply carries `sourceRejected` with the reason.
  `supersedes` names the directives (ids or labels) it replaces; they retire
  while it is in force. When the text conflicts with a current directive or a
  live instruction (same topic, token Jaccard of at least 0.35, or the same
  subject with contradicting quantities) and neither `supersedes` nor
  `coexists: true` is given, nothing is recorded and the reply is `{status:
  "needsDecision", conflicts: [{id, label?, kind, text, topic?, score,
  reasons}]}`. Otherwise it replies `{directiveId, label, status, provisional,
  supersedes, note, sourceRejected?, conflicts?}`. A `supersedes` cycle is
  refused. `expiresWhen` is `{kind: "itemCompleted", workItemId}`, `{kind:
  "at", at}` or `{kind: "commitLanded", sha}`. `commitLanded` never fires on
  its own yet: the directive stays in force until the user or the engine
  calls `expireDirective`.
- `directive_list {status?, topic?, workItemId?}` returns the directives that
  apply to the item (default: the caller's), Space-root ones included, as
  `{inForce, proposedNotInForce, retiredCount}`; `status: "retired"` lists
  `retired` instead of the count, and `status: "all"` adds `rejected`.
- `directive_record_copy {directiveId, kind, locator, idempotencyKey, hash?}`
  records where the directive's text was copied (`instruction`, `claudeMemory`,
  `artifact`, `repoDoc` or `chatPacket`) so the copy can be retired when the
  directive is.
- `directive_lifetime_get {workItemId?}`: the directive lifetime at every level (global, Space, items on the path up) and the one that applies, with its source. Every role reads it (R11): Workers (and so reviewers), Verifiers, Leads, Managers and Coordinators have this tool; the plain (no-role) and Admin catalogs, which sit at the Antigravity tool budget, read the same reply from `directive_list`'s `lifetime`.
- `directive_lifetime_set {level: global|space|item, days?|hours?|clear?, workItemId?, sourceMessageId, sourceExcerpt?, idempotencyKey}`: set or clear the lifetime (1 h to 90 d). Only a Manager or a Coordinator sees it and may call it (the engine also still accepts a roleless chat with live workers), and only citing a message the user typed in its own chat (verified like `directive_propose`) that asks for that level and that value or a clear, naming one level and one duration; an unrelated or ambiguous message is refused (`Not set: …`) so the caller asks the user to confirm. It re-dates every default-basis directive in force under that level in the same batch.
- `directive_list` entries in force carry `lapse` (`at`, `itemCompleted` or `commitLanded`), `lapsesAt`, `lapseBasis` (`default` or `explicit`) and, on the lifetime, `lapseSource` (`builtin`, `global`, `space` or `item:<id>`) and `lifetime`. The reply's top-level `lifetime` is the `directive_lifetime_get` reply for the item.
- Routing (T16, capability `directive-routing-v1`). `directive_propose` also takes `target` (a `mast://work-item/<id>` link, a full id or an 8-hex short id of an item below the caller's project; Managers only, down the tree only), `keepHere` (keep it in the caller's own set) and `routingReason` (required with `keepHere`). With `target`, `scope` reads relative to it: `project` (default) is the target's project, or the target itself when it sits right under the caller's project; `item` is the target; `spaceRoot` is refused. The reply adds `routedTo`. An upper Manager (one whose project has sub-projects) proposing for its own project with neither may get `{status: "needsRouting", candidate: {target, title, reason, hintSource}, note}` when the text or cited message names an item below, or the topic's first segment is used by exactly one sub-project; nothing is recorded. `keepHere` is refused once the Manager's own set holds 20 directives in force, naming the oldest decisions. A proposal that supersedes an upper project's directive not routed to its project returns `{status: "needsDecision", upperDirectives, options}`.
- `directive_route_propose {directive, target, reason, idempotencyKey}` (Managers only): propose moving an existing directive of the caller's project (or the Space root, for a top-level project's Manager) into the set of an item below. Replies `{status: "routeProposed", directiveId, label, target, note}`. The directive stays in force where it is until the user answers **Move** (re-scoped in place: same id and label, one more `routedBy` step, and a decision or task now lapses when the new scope item completes; overrides and explicit dates keep theirs) or **Keep here** on the Directive changes card. Accept all applies every open Move.
- `directive_list` reads the item's project set: the Space-root directives plus its project's own (an item outside every project gets the directives on its ancestry). `includeRouted: true` (a Manager with sub-projects) adds `routed: [{project, title, shortId, directives}]`. Entries carry `routedFrom`, `routingReason` and an open `routeProposal` when set.

`work_outline_propose_instruction` also takes `supersedesProposalId`: a pending
instruction proposal in the same Space that the new one replaces. Approving the
new proposal rejects the old one in the same write ("Superseded by proposal
…"), so it leaves Needs You without a separate dismissal.

`directive_propose` and `directive_record_copy` count as state-changing for the
Manager status nudge.

### Approved-build recovery tools

An approving review verdict is stored with a pending build request, so the build
starts once even after a restart or a lost notification (design and failure
matrix: `docs/internal/approved-build-recovery-matrix.md`). Two tools:

- `approved_build_verdict {sha, approved}` is the reviewer's (it is naturally idempotent per dispatch).
  It is in the Worker and the Verifier catalog because a reviewer has whichever
  profile its item gives it (a reviewer Mast starts on a Worker's item has the
  Worker profile); the engine refuses any chat that is not the reviewer
  of a review Mast started for this item and commit, and the caller is the
  token's chat, never an input. `sha` must be the full 40 hex digits and resolve
  in the item's repository. A refusal is `{outcome: "refused", reason}`: it is
  audited, takes no slot and changes nothing. An approval needs a suite frozen
  by the item's Manager; without one it is stored `blocked` ("no frozen
  suite") and starts when one is frozen. A rejection is final for its dispatch.
  The review prompt names the tool only when the engine has a build queue, and
  never makes it required: `review_publish` still completes a review.
- `approved_build_control {action, item, idempotencyKey, suiteId?, argv?, host?,
  timeoutSecs?, sha?}` is the Manager's, in neither the Worker nor the Verifier
  list and refused for any other chat. `freeze` (with `suiteId`) records the
  command approved builds run for the item (`validate_build_argv`, no env, the
  host must be a remote host that can fence, and a remote host runs `cargo`
  only). A suite is its command, host and timeout, so a successor that freezes
  the same command from elsewhere blocks no approval. `retry` (with `suiteId`
  and `sha`) runs a finished build again as the next generation; a build the
  host refused to start reads `blocked` until it is retried. `withdraw` (with
  `sha`) calls off a request that has no job yet; a request that has a job is
  cancelled with `build_cancel`. A build rejected by a review is not retried: it
  needs a fresh approval from a new review.

Approved builds run on a remote host only, and a `queued`, `running` or
`succeeded` job with the same host, Space, directory, command and commit is
adopted rather than duplicated (a manual build of a short sha or from another
directory does not match, and a second build runs).

`quota_status {}` returns this device's cached account quota windows and any
token totals recorded for the calling chat. It also carries `broker`, the quota
broker's compact view (under 550 bytes):
`{"active":true,"hard":0.85,"soft":0.78,"providers":{"agy":{…},"claude":{…},"codex":{…}}}`.
Each provider has `used` (0 to 1, the highest of its windows and credit budgets;
`null` when unknown) and `inflight` (reserved, currently always 0 because nothing
dispatches), plus these only when they apply: `cap` (its own hard cap), `credit`,
`signIn` (needs sign-in), `estimated` (`used` is a local estimate, not a
reading) and `stale`. Provider samples use their original observation time for
freshness, including time spent in the Claude account cache; a retry cannot
renew that time. Expired or reset provider samples do not produce a `wake`
warning. Local estimates retain their poll-based diagnostic age and soft-cap
warnings, but cannot authorize delivery. When a provider is at or above the soft cap, `wake` holds
one line such as `quota: codex 80% (soft cap 78%)`; otherwise it is absent. If
the broker cannot be built, both are left out and the rest of the reply stands.

Reading `quota_status` probes each provider that is due (at most every 90 s,
180 s for Antigravity), in parallel, so a call can wait on the slowest usage
service. A call made while another is probing does not wait for those probes; it
returns the last data (`used` is `null` before the first reading).
Probes use the live sign-in on this device and never refresh a token. Verified
Claude usage-endpoint throttling retains a prior provider sample (or seeds a
cold broker from the token gate's verified cached reading) only on the same
source and credential generation, bounded by `reservation_ttl` (normally 10
minutes, capped at 15 minutes) from the original observation so every admitted
launch stays reserved across the window. `quota_status` can keep that provider
percentage and later mark it `stale`; expiry or a window reset hides its windows
from headroom and suppresses its wake warning. Admission still requires a
sample within that original freshness budget. Confirmed missing credentials
invalidate the source; an indeterminate credential lookup holds the route
without treating it as sign-out. Other failed probes use a local estimate from
`token-usage.sqlite3`: the last good reading from the past 5 hours, scaled by the
growth in that harness's recorded tokens; otherwise usage is unknown. Fresh
fallback estimates keep their existing diagnostic age and wake warnings but
cannot authorize dispatch. The call itself still changes no work.

`quota_status` takes no arguments, is listed only
for Managers and Leads, and the engine refuses it unless the chat currently holds
a Manager or Lead role whose scope item is not archived. The same call works from
a shell as `mast agent-tool quota_status --json '{}'` (`--peer <name>` uses a
saved pairing).

### Project manager grant

The chat that holds a project's **manager** role (the standing role record,
`role: manager`, scope item = the project) gets a standing grant over that
project's subtree. It has no expiry and belongs to the role, not the chat, so it
moves to the successor on hand-off and ends for the predecessor at the same
moment. The engine re-derives it from the synced role record on every
`AgentAuthenticate` and `AgentToolCall`, exactly as it does the personal
assistant flag and admin grants, and `AgentOrigin.managerScopeItemId` carries
the project item. A chat with no role, a superseded predecessor, a chat holding
the `assistant` role, and a manager whose scope item is archived or missing
have no grant.

| Tool | With the grant |
| --- | --- |
| `read_chat`, `send_message`, `wait_for_turn`, `interrupt_chat`, `respond_to_input`, `get_chat`, `list_chats` | Every chat assigned to an item inside the project, however it was started (including by hand), plus every chat that held a role scoped inside the project (its own archived predecessors, which `list_chats` never shows but `read_chat` reads by id), never itself. Archived chats only for `read_chat`, `get_chat`, `list_chats` and `archive_chat`. The grant bounds the manager's reach: a chat it created or a parent link that points outside the project is refused like any other chat of another project, and the manager's own other routes (children, parent, item subtree) add nothing. Chats of any other project or Space are refused as if they did not exist. |
| `archive_chat` | The same chats, with the usual finished-worker check (`force` with a reason otherwise). |
| `work_queue_read`, `work_queue_set`, `work_queue_pause` | The queue of the project only (an admin chat names any project of its Space). Items and `before`/`after` anchors must sit inside the project; the project item cannot be queued. `work_queue_set` places, moves, removes, sets prerequisites or a completion criterion (`reported` or `landed`), offloads (blocked with a reason) or resumes an entry. A prerequisite must be another item of the project; an entry waiting on one shows as `waiting` with `waitingOn` naming it and why. `work_queue_pause` needs a reason from a Manager (optional for an admin), recorded as the Manager's and shown beside the pause in the Tracker and on the project page; a resume's reason is checked for a Manager but not kept; a Manager can lift only a pause a Manager set, while a user's or admin's pause can be lifted only by a user or admin. Refused for workers, other projects' Managers and a superseded Manager; the holder is checked on every call and again under the registry lock. A retry with the same `idempotencyKey` changes nothing twice. An offload whose reason names the user, a decision, approval or input with no open Required Action under the item still applies and returns an advisory `warnings` array. |
| `work_outline_admin` | Steps on items and chats inside the project only. A step that names an item outside the subtree, creates or moves at the Space root, adds a Space-wide instruction, assigns a chat that is not already in the project, or edits, moves, archives or re-flags the project item itself (it is a container: the manager adds and moves things under it) is refused before anything runs, and the registry writer re-checks the holder and every target under its lock immediately before each write, so a concurrent move or hand-off cannot slip one through. The bulk count is the concrete effect: an archive or restore counts its whole subtree and a template apply counts each child, with ids resolved the way execution resolves them. The approval request is anchored to the project item and is per holder, so a successor's is a distinct request. No instruction-proposal steps, and `read` shows only the subtree. Over 10 changes still opens the "Approve bulk change" Required Action and needs the user's approval (the confirm token is per chat). Attributed "by project manager <title>", never as the user. |

The workflow-pack tools stay admin-only. Every other tool is unchanged.

A Manager is read-only unless its project says otherwise. Every run of a chat
holding the manager role is forced to the read-only sandbox, whatever its stored
config says, and `run_command` refuses it ("a read-only Manager cannot start
commands"), so it cannot edit files or start shell commands. The stored config
still caps the workers it starts. The choice is the project's
`WorkOutlineMutate` op `setManagerReadOnly {workItemId, readOnly, operationId}`
(user only: an agent's call is refused. `mast_manage` calls it as the user, except that a chat refuses to turn it off for the project it is the Manager of, holds the reserved successor role of, or is first starting as the Manager of: that is the user's choice alone).
It lives on the project's Manager role record (`readOnly`, absent means on) next
to the worker default model, and creates the record's placeholder when the
project has no Manager yet. Hand-off, adoption and rotation never rewrite the
row's settings (`readOnly`, `readOnlyOps`, the worker model, the fallback
chain), only who holds the role. The host reads it at each dispatch, so turning
it off applies from the Manager's next run and never to the sandbox of a turn in
progress: `run_command` refuses a Manager whose current run started read-only
until that turn ends, while turning it on refuses it at once. A request rebuilt
from an earlier run (a steer or input answer that starts a new turn, a retry, a
crash revival) takes the chat's stored sandbox again when the setting is off, as
a fresh send would, and is restricted when it is on; a hand-off
successor reads it at its own launch. A retried operation id applies once, even
after a later change. With it off, runs keep the chat's own sandbox and
approvals and `run_command` follows the ordinary rules; the role instructions
and worker default still apply. A read-only Manager on a harness with no
read-only mode (the ACP agents) is refused at launch and at the next send that
adds the role. When a worker
launch (`create_chat` with `workItemId`) names neither harness nor model, the
engine picks the project's worker default, and the reply carries the resolved
`config`. A Manager chat that predates role instructions gets the role on its
next user send, keeping its selected instructions and any queued pins; a send to
a Manager hosted on a device without `manager-role-v1` is refused with "Update
Mast on the device hosting this Manager". Wakes from `report_to_parent` do not
add the role until the next user send.

`WorkOutlineMutate` op `setManagerWorkerModel {workItemId, workerModel,
operationId}` follows the same rules for the role's `workerModel`: user only,
project only, an operation id applies once, and null restores the Sonnet 5.5
default. The harness must be a known one.

`WorkOutlineMutate` op `setManagerFallbackChain {workItemId, fallbackChain,
operationId}` replaces the role's `fallbackChain` (entries of `{harness, model?}`,
at most 8): user only, project only, an operation id applies once. Every harness
must be a known one. An empty chain turns the fallback off. When the Manager's
provider runs out of credits or hits a usage limit, the engine hands the role
to the first entry after the one the Manager is on whose harness is enabled;
entries that are unknown, disabled, not installed or mock are skipped. With no
usable entry left the Manager chat gets a notice and the project gets one
Required Action.

Precedence: a grant the user made on purpose wins. A chat that also holds a Space admin grant, or is the personal assistant, gets that wider reach in every tool, and the manager's narrower reach does not apply on top of it (the engine leaves `managerScopeItemId` empty for it).

The writer also re-reads, under its lock, the current assignment of any chat a step reassigns, and re-counts a cascading step (an archive or restore covers the subtree as it is now, a template apply covers the template's nodes under each child) against what the user approved, or against the 10-item threshold when no approval was needed. Before any write, the batch is priced in order on a scratch copy of the registry, so a template or new item an early step sets up counts toward the later steps; a step an earlier attempt already committed costs nothing. The budget is one per batch (chat, idempotency key and steps), shared by the call, its retries and a restart: the writer reserves each step's charge under its lock and persists it before the write, and gives it back if the write does not commit, so a crash can only over-count and cumulative effects cannot pass the approved total. A fresh approval is for what is left, on top of what is already spent, and whether a retry must ask again compares the remaining work with the batch's remaining allowance (the 10-item default only for a new batch). The budget fails closed: if it cannot be saved or was unreadable the step is refused, and a batch that already committed steps but has lost its budget record is not started over (use a new idempotencyKey). A create counts the template it expands under its parent. A step that would pass what is left is refused with nothing changed. The approval records the count the user was shown, a confirm token is refused if the batch now affects more, and the request's operation id and dedupe key include that count, so a preview that grew is a new request rather than a replay of (or conflict with) the old one. More exactly, the request and its token are bound to one execution (the idempotency key) and to the resolved preview (target ids and counts, not just the raw steps and a count). A token is claimed atomically by one execution; its retries resume that claim even after their own earlier steps moved the preview, and no other execution, chat or changed preview can use it. The preview digest covers what is displayed and which items each cascading step affects, and the writer re-checks the affected items under its lock. Confirming before the user approves, or a dry run, only validates: the token is claimed, with its allowance installed in the same step, when the approved batch starts to run. Only the guarded bulk approval may raise its Required Action on the project item; every other request still sits on the chat's own item.

Mixed versions: the field is optional on the wire. An engine that predates the
grant sends none, and a client that predates it ignores it, so the grant is
simply absent there and a manager is refused its project's chats (never
widened). The engine advertises `project-manager-grant-v1`; place a manager
only on a host that lists it. The chat tools learn the project's chats from
`chat_project_scope_chats` (`managerChatIds`, empty for everyone else).

Without a token (a human running `mast mcp` in a terminal) the original tools
work unattributed and unscoped. Contract:
`docs/internal/plans/work-outline/m0-contract.md`, "Milestone 4 agent tool discoveries".

### Work item links

`work_outline_create_child` requires `title`; `idempotencyKey` is derived per turn when omitted. It accepts `linearIssue` as a Linear issue identifier or URL, as well as `description`, `parentWorkItemId` and `status` (`pending` or `active`). The parent can be the caller's item, a descendant, or an item in its project. Without a parent, the project's worker destination is used when configured; otherwise the caller's item is used.

`work_outline_link` requires `workItemId` (and takes an optional `idempotencyKey`), and exactly one of `linearIssue` or `pullRequest`. It attaches that reference to the caller's item or a descendant. It makes no network request.

### Living docs

`living_doc_register` (Manager, Lead of the project and admin) requires `doc`; `idempotencyKey` is optional. It accepts `op` (`register` or `unregister`), `owner`, `linkedReqIds`, `projectId` and `watchGlobs`. `watchGlobs` is a list of repo-relative globs: a landed commit that touches a matching path owes the document an update. The globs are merged into the row, deduplicated and never removed. An absolute glob, a glob with an empty, `.` or `..` segment or a backslash, an empty glob, more than 64 globs, or globs on `unregister` is refused. Omitting the field keeps the row's globs. See `docs/internal/living-docs.md`, "Registering".

`living_doc_register` with `op: exempt` (Manager or admin only) takes `doc`, `commit` (the SHA that lands, recorded before the land) and a non-blank `reason`. It excuses that one landed commit from owing the document an update; it does not clear earlier debt. While a document is owed or drifted, completing a work item in its line (or creating one already completed under it), the spec audit and closeout are refused with no override. The same refusal ("a land is still being checked for doc debt; retry shortly") applies while a landed commit's doc debt is not yet recorded. See "Exemptions" and "Doc debt gate" in `docs/internal/living-docs.md`.

`spec_loop` (the project's current Manager and admin chats only; refused for Workers, Leads, Verifiers, a superseded Manager and other projects' chats; the project must be live) takes `op` (`start`, `stop` or `status`), `specArtifactId` (the first start) and `projectId`. The loop never starts without this call. It advances until it blocks (a wait ends the task); a `start` after a `stop` that has not finished cancels the stop. See `docs/internal/spec-loop.md`.

### External runs

A run outside a local harness, such as a GitHub Codespace, is recorded on a work item as a synced `externalRuns` row. The row records durable intent. The registry tools below read or write that record and can show cached observations. They never invoke the launcher or contact the provider.

`work_item_external_run_upsert` requires `runTag`, which is unique within the item. Its identity is `(workItemId, runTag)`, so repeating a call leaves the recorded fields as they were (only `updatedAt` moves) and two callers registering the same run converge on one row. A call writes only the fields it supplies: `kind` (default `codespace`), `codespaceName`, `displayName`, `provider`, `sessionId`, `branch`, `ownerChatId`, `expectedAlive` and `outcome` (`done`, `failed` or `abandoned`). `workItemId` defaults to the caller's item and must be that item or a descendant. Setting `expectedAlive` to false, or an `outcome`, ends the run and stamps `endedAt`; an ended run needs `reopen: true` to be expected alive again, and `reopen` cannot be combined with ending the run. An ended run is never read as expected alive, whichever device wrote last. `idempotencyKey` is optional and derived from the call and the run's last update when omitted.

`work_item_external_run_list` is read-only. It returns the runs on the caller's item or a descendant (or an item in its project), leaving out ended runs unless `includeEnded` is true. Each run carries the recorded fields and `createdAt`, `updatedAt` and `endedAt`. A run whose item is gone is not listed.

It also reports what the hosting device observed, on by default:

- `capacity`: one line, such as `3/5 running, 6 boxes` (running boxes against the Space's cap, then all boxes that exist, Shutdown ones included). With a `boxLimit` set it reads `3/5 running, 6/15 boxes`; the limit is display only and never wakes anyone. It is left out when the device has not read the box list yet.
- `obs` on each run: `state` (`running`, `done`, `failed(N)`, `orphaned`, `stalled`, `needsHuman` or `unknown`), `for` (time in that state), `seen` (age of the observation) and `why` (a reason of at most 60 characters). A device that does not own the Space answers `unknown` with `not observed on this device`. Ended runs have no `obs`.

`observed: false` leaves `obs` and `capacity` out. `observed: "full"` adds `exitCode` and `idleS` to `obs` when known, and `ghProblem` when `gh` could not be used. Any other value is rejected. The summary is device-local and read from memory: the call never contacts `gh`. Five live runs add about 160 tokens.

`orphaned` means no exit was seen, not that the run died. Only a box that is exactly Shutdown, or an Available box whose tmux session is gone, reads that way. A starting or stopping box, an unreachable `gh` or a restart reads `unknown`.

The poller behind it is read-only and uses the user's own `gh` login on the Space's owning device. It never starts, stops, creates or deletes a box and never logs in. The Space settings it reads (`externalRuns` in the settings row, set with the `setExternalRunSettings` mutation) are `capacityCap` (default 5), `boxLimit` (optional; the account's limit on existing codespaces, unset by default), `staleDays` (default 7), `runDir` and `tmuxSession` (both may use `{runTag}`), `exitFile` and `outputFile`. Without `runDir`, `exitFile` and `tmuxSession` a box is listed but never probed.

An orchestrator is woken (event kind `ExternalRunChanged`, following the chat's master wake switch only) when a run is done, failed or orphaned, when running boxes reach the cap, and once when a run stays unknown for 15 minutes. See `docs/guide/orchestrating.md` for the one remaining wake race.

### Managed Codespace tasks

`work_item_codespace_task` runs through a launcher and playbook configured on the Space's owning host. It acts on the calling chat's work item by default, or a descendant selected by `workItemId`. Launch, resume, stop and cleanup require a writable chat and the user's approval of the exact action and scope. A host deny takes precedence. Use `mode: requestApproval`, wait for the user to approve in Required Actions, then call `mode: execute` with the same inputs. Poll `mode: status` with those inputs. The read-only `inspect` action uses execute and status without an approval.

Launch and resume require `scope`. A link to the item plan can be part of the scope shown on the operation's approval card. Supply an `idempotencyKey` for resume, stop and cleanup, and reuse the same inputs and key on retries. Launch and resume record the managed run in the same Tracker registry as manually registered runs. See the [Codespace launcher guide](internal/codespace-launchers.md) for host configuration, lifecycle gates and adapter requirements.

### Parent links

A chat created through `create_chat` records the creating chat as its parent:
`Chat.parent_chat_id` (proto) ⇄ `parentChatId` on the registry/workspace chat
row (`Mutate createChat { parentChatId? }` → `WorkspaceHost::create_chat_with_parent`).
The default is the token's chat; for a human caller (no token) an explicit `parent` argument
(id, prefix, or title) overrides it. `list_chats { parent }` returns a chat's
children, and every chat summary carries `parentChatId`. The field is additive
and serde-defaulted: rows written by older engines read as parentless, and a
dangling id (parent deleted) is tolerated rather than cascaded.

The left sidebar hides chats that have a parent: `AppState::visible_chats`
(the Sessions list, project tabs, jump slots) and the Archived section both
require `parent_chat_id == None`. Children remain addressable by id, deep
link, and every MCP tool; `list_chats { parent }` is how an orchestrator
finds them.

Runs of project chats on every harness get the server except Mock; projectless
chats and title runs launch exactly as before. Cursor receives it as the SDK's
`mcpServers` option (stdio, the token in `env`), passed on `Agent.create`,
`Agent.resume` and every send. The SDK's per-run store keeps neither the server
nor the token (checked live on 2026-11-23: the agent record has no MCP fields
and the token is in no file under the state directory), so each send has to
carry them. The tools run headless without an approval prompt, so a worker's
`report_to_parent` does not stall. OpenCode receives it as an `mcp` entry in the
`OPENCODE_CONFIG_CONTENT` environment of its per-run `opencode serve`, layered
over the user's own config. A run attached to an already-running OpenCode
server gets no tools.

## Tools

Chats are referenced by full id, a unique id prefix, or an exact title.
Projects by id, path, display name, or unique path suffix. Devices by id or
name (default: the local engine's device).

| Tool               | Engine calls                                              |
| ------------------ | --------------------------------------------------------- |
| `whoami`           | `LocalDevice`, `EngineInfo`, origin chat summary          |
| `list_devices`     | `WatchDevices` snapshot                                   |
| `list_projects`    | `WatchSpaces` snapshot                                    |
| `list_harnesses`   | `ListHarnesses`                                           |
| `list_models`      | `ListModels {harness}`                                    |
| `model_stats`      | `GetModelStats` (read-only; every role but Worker and Verifier) |
| `refetch_pricing`  | `RefetchPricing` (fetch the price list now)               |
| `list_chats`       | `WatchChats` + `WatchSessions` snapshots (status merged)  |
| `get_chat`         | above + `WatchDocMessages` opening frame (pending input)  |
| `create_chat`      | `Mutate createChat` (+ `renameChat`; optional first send) |
| `read_chat`        | `WatchDocMessages` opening `reset` frame, rendered        |
| `send_message`     | `QueueCommand` Run / Steer, or `QueueMessage`             |
| `report_to_parent` | `ReportToParent` (wake queue, "worker report" event)      |
| `wait_for_turn`    | `WatchSessions` until the chat settles                    |
| `interrupt_chat`   | `QueueCommand` Interrupt                                  |
| `respond_to_input` | `QueueCommand` RespondInput                               |
| `archive_chat`     | `Mutate setChatArchived`                                  |
| `briefing_read`    | `AgentToolCall` (read-only; latest results artifacts)     |

Watch streams are the engine's only read surface (there is no one-shot "get
transcript" RPC); a snapshot is "subscribe, take the first item, drop" — drop
cancels server-side, exactly what the sidebar does on attach.

`briefing_read` returns the latest results artifact of one scheduled task, or of
every task in the caller's Space, so a chat on any work item can see what a
briefing found without `read_chat` or Notion. It takes optional `task` (a task
name, task id or results artifact id; omitted means all) and `index` (run times
only, no content). It replies `{briefings: [{task, taskId, artifactId, title,
revision, runAt, runAtLocal, runId, workItemId, content, contentTruncated,
contentAvailable}], needYou}`.

- `task` is the task's current name when this device knows the task and it
  belongs to the briefing's Space, so a renamed task is found under its new
  name, its old name and its id. A task's name is never applied to a briefing
  in another Space.
- `runAt` is when the newest genuine revision was published, in epoch
  milliseconds, and is the same on every device. `runAtLocal` and the chat-start
  index show it in the time zone of the device hosting the chat.
- `content` is that revision exactly as recorded, never a later edit of the
  file. It is capped at 128 KB for one briefing and 32 KB each for several,
  with `contentTruncated` set when cut.
- `contentAvailable` depends on the request. With content, true means the
  content was read; false means it was not read, either because the file lives
  on another device or because its recorded content could not be read. With
  `index: true`, it only says the file is on the device answering and promises
  nothing about a later read, which can still fail. Open the artifact in Mast
  when content is missing.
- `needYou` counts open Required Actions from scheduled tasks. For all tasks it
  is every one in the Space, including failed runs and tasks that have yet to
  publish. For a named task it is only that task's own, found by task identity
  (the hash in its results role, which a failed run's key also reduces to), so
  another task sharing the work item is not counted and no local schedule is
  needed.
- Only a Background run of the task can have written a result. An ordinary chat
  cannot publish the reserved `scheduled-results:` role. Each revision a
  Background run publishes is stamped with its task identity, and the newest
  stamped revision is the one returned. That revision is kept past the
  artifact's revision-count and size limits, so later edits by anyone else never
  push it out or hide it, and deleting the publishing chat does not hide it.
  Revisions published before stamps existed are stamped by the owning device,
  never by a read (reading changes nothing): once at startup after the registry
  has synced, and when the publishing chat is deleted on that device, while the
  chat still proves them. Until then they are verified through their chat; one
  whose chat is already gone unstamped cannot be verified and is not returned.
- `task` matches exactly first. With no exact match, a label ending in a
  display time (`Morning briefing 07:30`, `Mon 07:30`, `(07:30)`) is matched
  without the time, case-insensitively, and as a prefix of a task name or
  results title.
- An unknown task is an error that lists the tasks that do have results. Hosts
  that predate the tool answer `unknown agent tool`.

The lookup is `crates/engine/src/briefing.rs` and is built to be reused. A caller
builds a `BriefingQuery` for a `BriefingKind` (which artifacts count) and passes a
`BriefingScope`. Its `permits` runs on every candidate before it is listed or its
bytes are read, and a candidate it refuses looks the same as one that does not
exist; `permits_work_item` does the same for Required Action counts and has no
default, so a scope must decide for itself. Each kind also names who may have
written its artifacts (scheduled results use `run_provenance`): the lookup is
pinned to the newest revision that passes, and an artifact with none is treated
as absent. Scheduled results
use `SpaceScope`. Manager sessions add a `BriefingKind::ManagerStatus` for its
status artifact, its own provenance, and a scope that permits only artifacts and
work items inside the manager's project subtree.

`briefing_read {kind: "manager-status"}` reads a project's Manager status record
(default kind is `scheduled-results`). The scope is `ProjectSubtreeScope`: the
record on the nearest project around the caller (a manager's own project; for
any other chat, the nearest project at or above its item), and nothing else. A
nested project's chat never receives the enclosing project's record, and a chat
never receives another project's. A chat outside any project, or with no work
item, gets an empty list. The reply has the same shape, with one entry and `needYou: 0`. An unknown
`kind` is an error.

`briefing_read {kind: "edition", briefing?, date?}` reads one Daily Briefing
edition and returns `{briefing, edition}`. `briefing` is `"global"` or
`"space:<id>"` for the caller's own Space (the default); another Space is
refused. `date` is `YYYY-MM-DD` in the briefing's time zone, today by default.
A Space edition is the row its home device assembled, or `null` when there is
none. The Global edition is never synced: it is assembled on this device from
the Global feeds it has. Until per-Space access to the Global briefing exists,
an agent sees only the sections, asks and Not running lines of tasks that run
in its own Space; `counts` still cover the whole Global edition. `task` and
`index` are ignored. An edition is capped
at 64 KB (sections, asks and bodies are trimmed in a fixed order), well within
the single-briefing content limit, so it is never cut further.

The Manager status is published with `artifact_publish` and inline `content`
instead of `path`, because a manager cannot write files. `title` must be
`Manager status` and `role` `manager-status`; Mast puts it on the project item, so
every revision, from any chat that held the manager role, adds to one artifact.
Only the current chat of a project's manager may publish it. Any other caller,
a file `path` with that role, `pinAsPlan`, or another title or role is refused.
The document is a brief: it starts with `Updated: <date and time>` and has
exactly the level-two sections What I was doing, What is next and What I am
waiting on, in that order, each at most 1,500 characters. A Goals, Decisions or
Standing preferences section is refused: goals go to `directive_propose`
`kind: focus` and decisions to `kind: decision`. The old six-section layout
(headings in any case, extra sections after them) is accepted only until the
role publishes its first brief. The Coordinator status
(`role: coordinator-status`, title `Coordinator status`) follows the same rules,
with old free text accepted until the item's first brief. `content` and `kind` are optional fields: a host that predates them
rejects the call or reads the default kind, and nothing else changes.

`report_to_parent` is not a direct send (calling `send_message` targeting your
own parent is refused and directs you to `report_to_parent` so `completion` and
`finalHandback` are not lost): the
engine queues a "worker report" wake event (text capped at 4 KB, cut text marked)
and delivers it in the parent's next "Worker updates:" batch, only while the
parent is idle and the user is not drafting or recently active there (a user
send interrupts a wake turn). Holds on the user are bounded: a draft holds only
while the user acted in the chat within the last 5 minutes, and a draft or
recent activity holds a batch at most 10 minutes from when its window opened.
After that the batch goes out at the parent's next idle moment, even while the
user is typing. A running turn or a queued user message still go first. Replies
`{delivery: "queuedForParent", heldReason?, nextDeliveryAtMs?}`
(`nextDeliveryAtMs` is when a timed hold ends), or `parentReportsOff` when the
parent switched worker reports off in its Tracker tab (on by default).
`get_chat` on the parent shows what is still held as `heldUpdates: {count,
reports, reason, oldestAgeSecs, nextDeliveryAtMs}`. Only the device that hosts the parent delivers,
so a worker on another device than its parent gets an error and should rely on
`read_chat` / Required Actions.

`send_message` mode `auto` mirrors the composer for a user: idle → `run`;
working → `steer` when the harness steers mid-turn (claude, codex), else a queue
row held for the end of the turn; `awaitingInput` → refuses and points at
`respond_to_input`. From an agent, `auto` never steers: idle → `run`, working →
a queue row held for the end of the turn, so a Manager's note does not redirect
work in progress. An agent passes `mode: "steer"` to stop or redirect a running
turn. An agent's `auto` send with `wait: true` is a question, so it keeps the
composer's delivery and the reply covers it. `create_chat` reuse of a chat on an
item sends the prompt with the composer's `auto` delivery, so it still steers a
running worker.
A working row older than 45 s is treated as idle (the UI's staleness window).
A `send_message` to a finished scheduled run continues in that run chat; only
the composer opens a follow-up chat for a reply (see the scheduled tasks guide).
A per-task default for this is deferred (work item 9f302516).

`send_message` with `holdUntilWork: true` sends a held note: instructions for
the recipient that must not start a turn. Its `idempotencyKey` is derived per turn when omitted. It needs a
caller that Mast started in a chat, and it is refused with `wait`, `mode: "run"`
or `mode: "steer"` and for a message to your parent. The call returns
`delivery: "held"`, and no turn starts and no provider quota is requested, even
when the recipient is idle. The note waits in the recipient's queue until the
next delivery that starts or steers a turn for it, whether a person's message,
a queued note from an agent or a `run` or `steer` from any sender. That
delivery carries every held note, oldest first, ahead of its own message in one
provider prompt, and each note is its own transcript entry under its own header
and id. The user's own message is never prefixed or merged. A note kept past a
turn end, a restart or an instruction revision is still held, and a wake, a
context row or a revival never releases one. A recipient holds at most 32 held
notes and 96,000 bytes; a send over that is refused and says to send actionable
work instead, which delivers every held note first. Retrying with the same
`idempotencyKey` is safe.

`wait_for_turn` after a send is edge-triggered on the `Session` row captured
before the send: it returns on a new `last_completed_turn`, an
`awaitingInput`/`errored` stamp newer than the baseline, or a working→idle
edge. A brand-new chat has no session row until the host picks the run up, so
the wait keeps waiting in that case rather than reporting the unstarted run as
done (this was the one bug the first live run found).

### Result sizes

Some results are large and every later call resends them, so three tools return
less by default. Each has an opt-in to get everything.

- `mast_manage` is called as `{"method": <entry>, "params": {…}}`. A malformed
  call is refused with that shape, and a bad `params` names the guide entry and
  its example for the `op`, `action` or `query` you sent. Guide examples use
  real UUIDs for `operationId`. `updateWorkItem` and its `changes` refuse unknown
  fields and name the accepted ones; approving an instruction proposal needs
  `approvedText`.
- `mast_manage` takes an optional `view` next to `method` and `params`:
  `path` (dot path into the reply; an array segment is an index or an element
  `id`), `match` (equality on array element fields), `fields` (keys to keep),
  `limit`/`offset` (page an array; `nextOffset` says where to continue),
  `maxBytes` (raise the cap, at most 524288) and `full: true` (no cap). With
  `view` set, an array comes back as `{total, offset, items, nextOffset?}`.
  A reply over 64 KB with no `full` is replaced by
  `{truncated, bytes, maxBytes, shape, hint, retry}`; `retry` holds the exact
  `view` to send next (paging the largest array, keeping any `match`, `fields`
  and `offset`) and a `{full: true}` view. Example, one task's latest runs:
  `{"method":"ScheduledTasks","params":{"action":"list"},"view":{"path":"runs","match":{"taskId":"T"},"limit":3}}`.
- `list_friction` returns 25 reports by default (`limit` up to 500; `total` and
  `omitted` appear when some were left out), cuts `whatHappened`, `workaround`
  and `suggestion` to 300 characters (`<field>Truncated: true`) and leaves out
  `occurrenceHistory`. `full: true` lifts the text cut and returns history.
- `artifact_render_check` returns at most 4 KiB of JSON. Its `warnings` array
  contains up to 20 diagnostics, each at most 200 characters, with render
  errors listed first and prefixed with `Error:`. The byte limit can reduce
  the number of entries. `warningsOmitted` gives how many were dropped. Each screenshot has `path`, `width`, `height`, and
  `bytes` fields. Open the PNGs at those temporary paths on the rendering
  device. If rendering is unavailable, `renderUnavailable` is true and
  `warnings` explains why.

A standalone `wait_for_turn` now returns only the last assistant message that
has text, with at most its final 2,000 characters (reports put STATUS and
VERDICT last). For longer replies the head is dropped, `turn.truncated` is true
and `turn.chars` gives the original character count. Use `read_chat` for the
transcript. It defaults to the newest six messages, preserves the tail of
oversized messages, and provides `nextOffset` for paging when older messages
remain. `work_outline_read_subtree` caps items and rows per item.

## Smoke recipe

```sh
BIN=target/debug/mast
{ echo '{"jsonrpc":"2.0","id":1,"method":"initialize","params":{"protocolVersion":"2025-06-18"}}'
  echo '{"jsonrpc":"2.0","id":2,"method":"tools/call","params":{"name":"list_chats","arguments":{"limit":5}}}'
  sleep 5; } | MAST_IPC_PORT=27655 $BIN mcp
```

`create_chat` with `"prompt": "Reply with exactly the word pong", "wait": true`
against a live daemon returns the assistant's `pong` in a few seconds; archive
the chat afterwards with `archive_chat`. Unit tests (`cargo test -p mast-mcp`)
drive the whole tool set against an in-memory stub `RpcService`.
