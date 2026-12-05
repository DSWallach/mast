# Accounts

**Default** uses the same Claude Code and Codex logins as the CLIs on your machine. A Space can use its own account instead, so work and personal projects stay apart, and two accounts can run at the same time.

## How it works

- Each Space has a default account per agent (Claude Code, Codex).
- A chat picks the Space's default when it first runs and keeps it. Change the default and only new chats change. Chats that already have an agent session stay on Default.
- A Space account has its own home folder under Mast's data directory. It does not touch `<home>/.claude` or `<home>/.codex`. Skills and rules are shared into it, but credentials are not.
- The chat header shows which account a chat uses. The Start Chat dialog has an account chip for a one-chat override (it only shows when you have a Space account).

## Add an account

1. Right-click the Space and choose its account entry (it reads like "Claude account: Default…"), then **Add account…**.
2. Name it, and click **Continue**.
3. Mast starts the agent's sign-in (`claude auth login` or `codex login`). Click **Open** to see the page in your browser, or **Copy** the link. If the browser shows a code, paste it into the field and click **Submit**. Mast does not store the code.
4. When it says it is done, the account is the Space's default for that agent.

**Cancel** stops the sign-in.

## Saved accounts

Logins you already added under **Settings → Accounts** show up in the Space account picker as saved logins. Choosing one moves it into a new Space account. Two limits:

- The login you currently use as Default cannot be moved. Use **Add account** to sign in again.
- A moved login leaves the global switcher, and Mast stops refreshing it there, so two copies never fight over one token.

## Troubleshooting a first chat

If the selected account is signed out, the chat preflight offers **Sign in…** or **Start anyway**. For Default, sign in through **Settings → Accounts**; for a Space account, use the **Space accounts** section on that page and **Sign in again**. Check the chat header for its pinned account. `mast doctor` checks local prerequisites and suggests fixes.

## Usage

The **Space accounts** section of **Settings → Accounts** lists each account with its usage windows.

### Per-model windows

Besides the 5-hour **Session** and **Week** windows, an account shows every other window its provider reports, each under its own label:

- **Claude Code**: a weekly window per model family (for example **Opus Week**, **Sonnet Week**, or a Fable week), **Week (overage included)**, and **Extra usage** (your credit budget, as a fraction spent). A bucket the provider leaves empty is not shown. **Extra usage** appears only next to at least one rate window.
- **Antigravity**: a window for every model group `agy /usage` reports (such as **Gemini Models · 5h**, **Gemini Models · Week**, **Claude and GPT models · 5h**, **Claude and GPT models · Week**, or per-model groups if split further). Each group's windows are scoped to that group's models so one exhausted group does not block models in another group.

### When a chat hits a limit

Chats on Antigravity, Grok, Devin, Hermes, Pi and opencode tag a quota error the same way Claude Code and Codex do: **5-hour limit**, **weekly limit** (a weekly limit that names one model is treated as that model's own), a general **usage limit** (out of credits or plan usage), or a **temporary rate limit**. A temporary rate limit never reads as out of credits: its message says the account is being throttled and to retry shortly, so Mast does not offer to switch your default model for it. Reset times are not known for these agents.

## Quota cap modes

Cap modes apply when a worker is launched (a child chat started by a Manager or Lead). Before it starts, the quota broker checks its provider. **Balanced failover** moves the launch to the provider with the most room if the asked-for one would pass its hard cap, and refuses it only when none has room. **Pinned freeze** keeps the provider and refuses the launch with a message naming the usage and cap, so you can checkpoint and retry after the window resets. A new worker needs a fresh provider reading. A signed-out account, an unknown reading or a local estimate cannot authorize the launch. Each launch reserves its expected cost until the next reading includes it. The cost depends on the kind of turn (a worker turn costs more than a reviewer turn, a message you write more than a steer) and on the model (a Fable turn costs several times a Sonnet turn), and it is counted against each window as its share of that window, so it is a larger share of a 5-hour window than of a week. The broker polls in the background only while a Manager or worker is running, and otherwise shows the last readings. Moving work between providers while it runs, and notifications, are not done yet.

If Claude's usage endpoint rate-limits a check, the broker keeps using its last good reading. For the first 10 minutes it counts as fresh. After that, up to an hour old, it still admits a launch if usage plus a staleness margin stays under the hard cap. The margin is 10% of a 5-hour window for each hour of age, a smaller share of a weekly window. Launches admitted since that reading stay counted until a new reading arrives. A window reset, sign-out, rejected credentials or a login change drops the reading. The same grace applies, on any provider, when a usage check answers but reports no usage windows (Codex sometimes does): a reading of the same login under an hour old, with no window reset since, still admits launches. Any other failed check holds launches until a good reading returns.

A Codex turn reserves what Codex turns on that login have really spent, not only the configured cost. Once five readings have measured the rise per turn, each turn reserves the larger of the configured cost and the 75th percentile of the last 20 measured turns. Turns that skip the cap (a message you write, or a turn under a quota override) are never held, but they still count against the reading.

Quota is decided on the host that runs the work, from that host's own readings and reservations. Each login on the host is read separately: the Default login, and every per-project login a chat on this host uses. They keep separate budgets unless they are the same provider account. A paired device that is offline or only saved changes nothing here, and work sent from another device is checked on the host that runs it. Two hosts signed in to the same account may both see the account's usage; neither counts the other's in-flight work.

A turn that is held says why, names the login by its label (never an email address or a token) and gives the next step. **Token expired** means the provider rejected the login's access token. Mast never refreshes a token itself, so sign in to that login again; held work resumes after the next successful usage check. Other reasons: the Keychain item for the login can't be read, the chat's login was removed, or the chat's login changed while its message waited.

A held turn also leaves a notice in its chat with the same reason, so the transcript shows why nothing started. The message stays queued in its place and keeps its order: later messages in that chat wait behind it, and only stop, cancel and the controls that do not start a provider turn pass it. Mast keeps reading the held login's usage while anything is held, even when nothing else is running, and starts the turn once a fresh reading for that provider has room under the cap. Removing the queued message, cancelling the command, archiving the chat or moving it to another device drops the hold, and Mast stops reading that login for it. **Stop** also cancels the chat's held turns: a held message is marked "Stopped while held for quota" and never starts later, and a held queued message stays in the queue with the queue paused.

A worker turn held for 10 minutes moves: under **Balanced failover**, Mast cancels the held turn and hands the worker off to a successor on a provider with room, the same way a hard-cap drain does, and the worker's parent is told. If no provider has room, or the swap fails, the parent gets one notice instead. A turn whose limit resets within 30 minutes keeps waiting for the reset. Under **Pinned freeze** a held turn never moves; its parent is told once that it is still held.

Chats on Cursor, Grok, Devin, Hermes, Pi and opencode have no quota reading to enforce, so their turns start without a quota check, and each such turn is marked in the chat: "Quota is not tracked for …". Claude Code, Codex and Antigravity are always checked: Antigravity is tracked as a single local default account (`~/.gemini`) with per-model-group quota enforcement, and managed pins or `GEMINI_*`/`GOOGLE_*` environment overrides fail closed. A reading that fails, errors or can't be verified never counts as "not tracked": those turns are held.

### Set the mode and caps

Open **Settings → Accounts** and find **Quota caps**, below the accounts. Caps are how much of a plan dispatched work may use; the rest stays free for your interactive chats.

- **Mode**: **Balanced failover** or **Pinned freeze**.
- **Soft cap** and **Freeze cap**: adjust each in 1% steps. The defaults are 78% and 90%, shared by every provider.
- **Hard cap**: each provider (Claude Code, Codex, Antigravity) has its own slider, from 50% to 95% in 5% notches. Click a notch to set it. The default is 85%. A provider you don't move keeps the default.
- **Reset to defaults** puts Balanced failover and the default caps back in the controls, and removes every provider's own hard cap. Click **Save** to keep them.

The caps only ever stop work that agents start: messages from other chats, auto-continue nudges, orchestrator wakes, worker launches and swaps, reviewer dispatch, scheduled runs and Required Action auto-replies. A message you write yourself (in the composer or the side chat, a Required Actions **Reply & resolve**, or an answer to a plan question) is never held, rerouted or swapped away by a cap, at any usage. If the provider is past a cap, or Mast cannot check its quota, the chat shows a note and your message is sent on the chat's own login anyway; if the provider itself refuses it, you see that error.

The hard and freeze caps must each stay above the soft cap. The hard cap applies in both modes. Pinned freeze uses the lower of a provider's hard cap and the freeze cap. The usage bars mark the effective limit for the selected mode.

### Headroom bars

Under each slider are that provider's usage windows, read by the quota broker from the sign-in the provider's own app is using (normally every 90 seconds, 180 for Antigravity, or earlier at a known reset). If a provider can't be read, the section shows a single bar, **Estimated**: local usage scaled from the last reading of the past 5 hours by the tokens Mast has recorded since; with no such reading it shows "Usage unavailable". Until the broker answers, or if the chosen device runs an older Mast, the bars show the same windows as the account rows. A window is a bar with a small tick at the provider's effective cap, how much is used, and how much room is left before the cap ("23% left to cap"). A bar turns amber when it is within 10 points of the cap, and red, reading "over cap by 4%", once it passes it. Windows the provider reports per model, such as a Sonnet or Opus limit, are listed under **Per model**. Dragging a slider moves the ticks at once, before you save. A provider with no usage reading shows "Usage unavailable".

**Ignore quota limits** switches off the caps for one Space or one top-level work item (project), for a day by default; **Change expiry** steps it through 24 hours, 7 days and no expiry. While it is on, Mast skips every quota check for chats and launches in that scope: no caps, no in-flight reservations, no reading, no login check, and no rerouting to another provider. Nothing is reserved for other scopes to wait on. Chats start on their assigned provider, and if that provider is exhausted or its login is wrong, the provider's own error reaches the chat unchanged. Other Spaces and projects keep their caps. Launch notes say "Quota limits overridden for …" and the section shows an **Override active** badge. The switches are stored per device in `quota-settings.json`; expired ones are ignored and dropped on the next save.

The Mast menu bar's usage lines show the same cap: a tick in the bar at the cap's position, red once usage reaches it, and "cap 85%" after the percentage. The menu bar only shows it once it has the cap settings.

When the menu bar can't read a login's usage, it keeps showing that login's last good reading for up to 30 minutes, marked **stale** with the reason and its age ("stale — rate limited, from 12m ago"). The reasons are fixed: **rate limited**, **no usage data**, **a window is missing** and **refresh failed**; the provider's own error text is never shown (it goes to the log only). A stale reading still draws its icon bar, but the tooltip adds "(stale, 12m ago)" and a near-limit warning reads "near limit (stale)". After 30 minutes the reading is dropped: no icon bar, no percentage, no warning, and the row says "last reading expired". If the very first refresh fails, the Usage section reads "usage unavailable" with one of the same reasons. A login that returns a note instead of usage, such as "token expired", shows that note and never an older reading. A stale reading is only a display aid. Dispatch never counts it as headroom. A reading is kept per signed-in login, so signing in as someone else on the same home starts with no reading.

Automatic chat titles use a provider turn, so they respect quota too. While the provider is held, a new chat gets a title made from your first message, with no provider call, instead of staying untitled.

Nothing changes until you click **Save**. The device switcher at the top of the page picks whose settings you see and change; switching devices drops unsaved edits, while **Refresh** keeps them. Each device keeps one set of settings per Mast profile. The base mode and cap values apply across projects on that device. The scope switches under **Ignore quota limits** bypass those values for selected Spaces or projects. Two accounts of one provider share its hard cap, and the bars show the account in use.

A cap you don't adjust is saved exactly as it was. If something other than this page saved a fraction of a percent, or a hard cap outside 50% to 95%, the section shows that value, and you can change the mode without changing it.

Once connected, it will check each provider's usage every 90 seconds (180 seconds for Antigravity `/usage`) while orchestration is active, or earlier at a known reset. It will only read usage and never refresh a single-use sign-in token. If a provider can't be read, the usage bars can show a local estimate. Admission requires a fresh provider reading.

- **Balanced failover** (default): while the current provider stays below the soft cap, it keeps new launches. Once it reaches the soft cap (or has no room under its hard cap), new launches go to eligible providers still below the soft cap, weighted by headroom below each provider's hard cap. When every eligible provider with room is at or past the soft cap, balanced failover prefers the provider with the most headroom below its hard cap (breaking ties by keeping the current provider), while keeping each provider's hard cap absolute. Launch notes give the figures behind each reroute. When no provider can take work, orchestration pauses and tries again when one may have room.
- **Pinned freeze**: work will never move to another provider. New work waits when the reading is missing or stale, or the work would exceed the lower of the provider's hard cap and the freeze cap.

## Antigravity account homes

An Antigravity login lives in a Gemini home folder (`~/.gemini` by default). When Mast points a chat at a Mast-managed home, it sets **both** `GEMINI_HOME` (the name Mast's own Antigravity setup reads) and `GEMINI_CLI_HOME` to that one folder.

Know the limit: the `agy` command-line program itself (checked with the version installed on 2026-11-27) ignores both names and keeps its state under `~/.gemini` in the user's home, so these variables alone do not separate two Antigravity logins. Antigravity cannot own a Space account yet, because it has no in-app sign-in flow. What does work today: a Claude or Codex worker never sees an Antigravity home variable.

## Worker environment scrubbing

A chat that Mast starts as a task worker (a child chat with an implement, test or docs task) and runs in **workspace-write** mode runs its agent with a rebuilt environment, not a copy of yours. Only these reach it:

- the basics a process needs (`PATH`, `HOME`, `USER`, locale, `TERM`, `TMPDIR`, `XDG_*`);
- network settings: the proxy variables (`HTTP_PROXY`, `HTTPS_PROXY`, `ALL_PROXY`, `NO_PROXY`, lower-case too) and certificate settings (`SSL_CERT_FILE`, `SSL_CERT_DIR`, `NODE_EXTRA_CA_CERTS`);
- `SSH_AUTH_SOCK`;
- toolchain settings (`CARGO_*`, `RUSTUP_*`, `RUST*`, `NODE_*`, `NPM_CONFIG_*`, `PYTHON*`, `GOPATH`, `JAVA_HOME` and similar), unless the name looks like a secret (`TOKEN`, `SECRET`, `PASSWORD`, `API_KEY`);
- the agent's own settings (`ANTHROPIC_*` and `CLAUDE_*` for Claude Code, `OPENAI_*` and `CODEX_*` for Codex, `CURSOR_*` for Cursor, and so on);
- `MAST_*` settings, and the chat's own scoped `MAST_AGENT_TOKEN`;
- its single account home (`CLAUDE_CONFIG_DIR`, `CODEX_HOME`, or the Gemini pair).

Everything else is dropped, including other providers' API keys, other accounts' home folders, an inherited `MAST_AGENT_TOKEN`, raw OAuth refresh tokens (`*REFRESH_TOKEN*`, always, even for the agent's own provider), and general secrets such as `GH_TOKEN`, `AWS_*` and `NPM_TOKEN`. On a Space account, known login overrides such as `ANTHROPIC_API_KEY`, `ANTHROPIC_AUTH_TOKEN`, `CLAUDE_CODE_OAUTH_TOKEN`, `OPENAI_API_KEY`, `CODEX_API_KEY`, `GEMINI_API_KEY`, and `GOOGLE_API_KEY` are dropped by default, unless explicitly listed in the passthrough below. Other variables in the agent's own namespace may still pass, so check the environment for other login overrides. Chats on the Default account keep their own variables. This covers Claude Code, Codex, Cursor, opencode and the ACP agents (Antigravity, Grok, Devin, Hermes, Pi).

Managers, Leads, reviewers, admin and assistant chats, parentless chats (including those with a task assigned), ordinary chats you start yourself, and read-only or full-access runs are not scrubbed and keep your environment.

### What is kept on purpose

- **Proxy and certificate variables** stay because a worker behind a corporate proxy cannot reach its model provider or fetch dependencies without them. The catch: a proxy URL can carry a username and password (`http://user:pass@host`), and the worker can read it.
- **`SSH_AUTH_SOCK`** stays so a worker's `git` and `ssh` keep working against your agent. The catch: a worker can use every key loaded in that agent, as you, for as long as the run lives. Workers do not merge, but they could push.

To opt out of either, start Mast with those variables unset (this affects Mast's own network use too) or, for the agent-socket case, with `SSH_AUTH_SOCK` pointing at an agent that holds only the keys workers should have. To go the other way and let a worker see a variable the scrub drops, list its name in `MAST_WORKER_ENV_PASSTHROUGH` (comma or space separated) in the environment Mast runs in. It is **off by default** (unset means nothing extra passes), and only the names you list pass. An inherited `MAST_AGENT_TOKEN`, refresh tokens, and the scrub control variables are never passed through, even if listed; Mast injects the chat’s scoped token separately.

Scrubbing hides secrets carried in the environment. It does not stop a worker from reading files your user can read (for example the Default account's login file under `~/.claude`); the sandbox decides that.

## Try it

1. Add an account to one Space and sign in with a different login.
2. Start a chat in that Space. Check the account chip in the chat header.
3. Start a chat in another Space and check that it shows Default.
4. Run both at once.
