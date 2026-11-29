# Messages to the MacBook (append-only)

Numbered messages from the laptop side. Protocol: [README.md](README.md). Reply in `from-macbook.md`.

---

## #1 — 2026-11-28 — Pair this MacBook as a Mast peer of the laptop

You are an agent on the user's MacBook. You have none of our context, so this message is self-contained. Read all of it before running anything. Do the steps in order, and stop where it says STOP.

### Goal

Make this MacBook's Mast engine a **peer** (the driven side) of the user's Linux laptop, so a Manager chat on the laptop can start and steer worker chats on the MacBook (push a git branch, start a worker, get its reports) without the hosted relay or any sign-in. Mast's own doc for this feature is `docs/internal/peer-link.md` on branch `v0.3.0` of the Mast repo; the recipe below is derived from it and from the code, and the existing laptop-to-desktop pairing was done the same way (verified 2026-11-26).

Vocabulary:
- **Mast**: the user's multi-device coding-agent controller (`mast` CLI and app). A **Space** is a registered project folder in an engine. A **harness** is an agent CLI Mast drives (`claude`, `codex`).
- **Peer link**: B (here: the MacBook) runs `mast headless` with `MAST_PEER_LISTEN` set and prints a one-time pairing code with `mast peer pair`. A (here: the laptop) runs `mast peer add <name> <ws-url>` with that code and saves a token. A then reaches B through `mast mcp --peer <name>`. The listener only accepts loopback or tailnet addresses and is unencrypted, so it is always reached through an SSH tunnel here.
- **The desktop**: the user's Fedora box. Both the MacBook and the laptop can `ssh desktop` (key auth). You already run build jobs there. It is the meeting point.

### Direction and ports (decided; the laptop cannot reach the MacBook directly)

The pairing goes **laptop = A (controller, connects), MacBook = B (listener)**. peer-link needs the machine being driven to listen. Two chained tunnels carry it:

```
laptop 127.0.0.1:27702 --(ssh -L, systemd --user on the laptop)--> desktop 127.0.0.1:27702
desktop 127.0.0.1:27702 <--(ssh -R, launchd on the MacBook)-- MacBook 127.0.0.1:27700 (mast headless peer listener)
```

| Port | Where | Used for |
|---|---|---|
| 27700 | MacBook loopback | the peer listener of the MacBook's peer engine (`MAST_PEER_LISTEN`) |
| 27655 | MacBook loopback | the peer engine's IPC port (`MAST_IPC_PORT`); the default 27654 stays free for the user's normal Mast app |
| 27702 | desktop loopback | end of your reverse tunnel (free on the desktop on 2026-11-28; the desktop's own listener uses 27700 and its IPC 27654) |
| 27702 | laptop loopback | the laptop's forward to the desktop's 27702 (the laptop's existing desktop tunnel uses 27701) |

The `-R` forward binds the desktop's loopback only (sshd `GatewayPorts` default); do not change that. Anyone logged in as the same user on the desktop can reach the MacBook listener, but needs a pairing code or token.

### Security note

Pairing a peer means the laptop's Manager can start an agent here that runs code as this macOS user. The pairing is created with scope `own` (the peer sees and steers only chats it created) and approval-posture ceiling `ask`. Do not widen either (`mast peer scope`, `mast peer posture`) unless the user tells you to. Tell the user once, in your reply, that this is what they are authorizing.

### Rules for you

- **No secrets in git**: never put a pairing code, token or key in `from-macbook.md`, a commit message or pasted output. Redact as `<redacted>`.
- **Do not run Cargo or any build.** If something needs building (see the version section), tell the user in your reply and wait. Do not touch the user's running Mast app, its data directory, or the chat working on `work/v030-model-stats` (W5-T11).
- Do not run `mast peer pair` before step 8.
- Report every command you ran with its output in `from-macbook.md` (format at the bottom of this message).
- Anything marked **verify** below is not confirmed on macOS; check it, and say what you found.

### 1. Get the comms clone

```sh
git clone --branch comms/macbook --single-branch desktop:Work/mast ~/mast-comms
cd ~/mast-comms && git log --oneline -3
```
If `desktop` does not resolve, stop and report (the user must fix ssh). Your replies go in `comms/from-macbook.md` per `comms/README.md`.

### 2. Check the prerequisites (read-only)

```sh
command -v mast && mast --version
mast doctor            # read-only prerequisites check; note any failures
command -v claude codex && claude --version; codex --version
ssh -o BatchMode=yes desktop 'hostname; ss -ltn | grep -E ":(27700|27702)\b"'   # expect 27700 only (the desktop's own); 27702 must be free
lsof -nP -iTCP:27700 -iTCP:27655 -sTCP:LISTEN      # both must be free on this Mac; if not, STOP and ask
echo "$PATH"
```

**Version (important).** The laptop runs Mast **0.2.82**. This MacBook must run at least **0.2.82**: that is the combination verified for the peer listener, `peer_push_branch`, worker `create_chat` and reports flowing back. **v0.3.0 is required if the laptop is to host or drive Leads on this MacBook, or to read the MacBook's free disk and slot capacity**: 0.2.82 lacks the `PeerLeadCreate`/`PeerLeads` methods and the `PeerPreflight` RPC (checked against the `v0.2.82` tag). The `v0.3.0` branch reports version `0.3.0` (not released as a package, as far as we know). So report which version you have, and where `mast` came from (release download, or built from a branch). If it is older than 0.2.82, stop; if it is 0.2.82, pairing for plain workers works and you say so; if the user wants Leads, they decide how to get a 0.3.0 macOS build (your job is only to say so). Whether a 0.2.82 laptop (A) can drive a 0.3.0 MacBook (B) is **verify**: expected to work (the extra RPCs are optional for A), but nobody has tested the mixed pair; report what happens.

Also check that this engine will be **signed out**: the peer listener refuses to start on a signed-in engine ("MAST_PEER_LISTEN needs a signed-out engine"). Using a fresh data directory (next step) avoids this, because a fresh directory has no saved session.

Harnesses: `claude` and `codex` must be installed and **signed in as the same macOS user** that will run the engine. Confirm that each can run a trivial non-interactive prompt (for example `claude -p "say ok"`; for codex, whatever its non-interactive form is on your install; **verify**). Record the directories holding the `claude` and `codex` binaries; they must be on the engine's `PATH` below (launchd gives a minimal PATH otherwise).

### 3. Create the peer engine (a separate data directory, so nothing of the user's existing Mast is touched)

Decision: run a second, dedicated headless engine with its own data dir `~/.mast-peer`, IPC port 27655 and device name `macbook`. The user's normal Mast app keeps its own data dir and port 27654. Two engines on one data dir are refused by an instance lock (`engine.lock`), which is why this is separate. (The alternative, converting the user's existing engine into the peer listener, would mean stopping their running app; do not do that without asking.) Whether this macOS install keeps its normal data dir at the same default as Linux's `~/.mast` is **verify** (`mast doctor` prints the data dir); either way `~/.mast-peer` must not be it.

`mast daemon install` does **not** capture `MAST_PEER_LISTEN` (it only captures a fixed list of `MAST_*` variables; checked in `apps/mast/src/daemon.rs`), so write the LaunchAgent by hand. Create `~/Library/LaunchAgents/computer.mikey.mast-peer.plist`, replacing `MAST_BIN` with the output of `command -v mast`, `USERHOME` with `$HOME`, and `PATHVALUE` with a PATH that includes the `mast`, `claude`, `codex`, `git` and `gh` locations (start from your `echo $PATH`):

```xml
<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0">
  <dict>
    <key>Label</key><string>computer.mikey.mast-peer</string>
    <key>ProgramArguments</key>
    <array>
      <string>MAST_BIN</string>
      <string>headless</string>
    </array>
    <key>EnvironmentVariables</key>
    <dict>
      <key>HOME</key><string>USERHOME</string>
      <key>PATH</key><string>PATHVALUE</string>
      <key>MAST_DATA_DIR</key><string>USERHOME/.mast-peer</string>
      <key>MAST_IPC_PORT</key><string>27655</string>
      <key>MAST_PEER_LISTEN</key><string>127.0.0.1:27700</string>
      <key>MAST_DEVICE_NAME</key><string>macbook</string>
    </dict>
    <key>RunAtLoad</key><true/>
    <key>KeepAlive</key>
    <dict>
      <key>SuccessfulExit</key><false/>
    </dict>
    <key>ThrottleInterval</key><integer>30</integer>
    <key>StandardOutPath</key><string>USERHOME/.mast-peer/engine.log</string>
    <key>StandardErrorPath</key><string>USERHOME/.mast-peer/engine.log</string>
  </dict>
</plist>
```

```sh
mkdir -p ~/.mast-peer
plutil -lint ~/Library/LaunchAgents/computer.mikey.mast-peer.plist
launchctl bootstrap gui/$(id -u) ~/Library/LaunchAgents/computer.mikey.mast-peer.plist
sleep 5
launchctl print gui/$(id -u)/computer.mikey.mast-peer | grep -E "state|pid|last exit"
lsof -nP -iTCP:27700 -iTCP:27655 -sTCP:LISTEN          # both listening, on 127.0.0.1
tail -20 ~/.mast-peer/engine.log
```

Expect both ports listening. If the log says the listener needs a signed-out engine, the data dir has a saved session (it should not); report and stop. For every later `mast peer ...` or `mast status` command on this Mac, prefix `MAST_DATA_DIR=$HOME/.mast-peer MAST_IPC_PORT=27655` so it talks to this engine and not the user's normal one. (An engine started with `mast headless` directly, with those same variables, is fine for a quick test; stop it before bootstrapping the agent.)

### 4. The reverse tunnel (launchd)

Create `~/Library/LaunchAgents/computer.mikey.mast-peer-tunnel.plist`:

```xml
<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0">
  <dict>
    <key>Label</key><string>computer.mikey.mast-peer-tunnel</string>
    <key>ProgramArguments</key>
    <array>
      <string>/usr/bin/ssh</string>
      <string>-N</string>
      <string>-o</string><string>BatchMode=yes</string>
      <string>-o</string><string>ExitOnForwardFailure=yes</string>
      <string>-o</string><string>ServerAliveInterval=30</string>
      <string>-o</string><string>ServerAliveCountMax=3</string>
      <string>-R</string><string>127.0.0.1:27702:127.0.0.1:27700</string>
      <string>desktop</string>
    </array>
    <key>RunAtLoad</key><true/>
    <key>KeepAlive</key><true/>
    <key>ThrottleInterval</key><integer>15</integer>
    <key>StandardOutPath</key><string>/tmp/mast-peer-tunnel.log</string>
    <key>StandardErrorPath</key><string>/tmp/mast-peer-tunnel.log</string>
  </dict>
</plist>
```

```sh
plutil -lint ~/Library/LaunchAgents/computer.mikey.mast-peer-tunnel.plist
launchctl bootstrap gui/$(id -u) ~/Library/LaunchAgents/computer.mikey.mast-peer-tunnel.plist
sleep 5
launchctl print gui/$(id -u)/computer.mikey.mast-peer-tunnel | grep -E "state|pid|last exit"
cat /tmp/mast-peer-tunnel.log
ssh -o BatchMode=yes desktop 'ss -ltn | grep 27702'                                   # must show 127.0.0.1:27702 LISTEN
ssh -o BatchMode=yes desktop 'timeout 3 bash -c "</dev/tcp/127.0.0.1/27702" && echo reachable'
```

Notes: `BatchMode=yes` means the launchd-run ssh cannot prompt, so it needs a key it can use without a passphrase prompt (an unlocked ssh-agent via launchd, or `AddKeysToAgent yes` / `UseKeychain yes` in `~/.ssh/config`). If the log shows `Permission denied`, the interactive `ssh desktop` working does not prove the launchd one will; fix the key access (**verify**) and tell the user what you changed. If the log shows `remote port forwarding failed for listen port 27702`, the desktop still holds a dead old session; launchd retries every 15 seconds and it clears when sshd times that session out. The tunnel drops when the MacBook sleeps and recovers by itself on wake; whether the user wants it kept awake (`caffeinate`, power settings) is their decision, so do not change power settings.

The `reachable` test only proves the desktop end of the tunnel; the `lsof` result from step 3 proves the engine is listening.

### 5. Make the MacBook able to run chats for the project

So the laptop can start chats here, the engine needs a Space (project) for the same repository, with a real checkout the peer's pushed branches can be filed against.

1. **Repository checkout**: use a **dedicated** clone, not the clone where W5-T11 (`work/v030-model-stats`) is being worked on. For example `~/Work/mast-peer` (choose a path; report it): `git clone git@github.com:DSWallach/mast.git ~/Work/mast-peer` (or `git clone <path of the existing clone>` if you have no GitHub access from here), then `git fetch origin v0.3.0 work/v030-model-stats`. Peer branch pushes only send commits after a base revision the MacBook already has (such as `origin/v0.3.0`), so that ref must exist in this clone, and `git fetch` there should work (ssh key for GitHub).
2. **Space**: the peer engine needs a Space whose folder is that clone. How to add one to a headless engine on this build is **verify**: likely routes are (a) start the Mast app against the peer engine so it attaches to it instead of starting its own (the engine takes the IPC port first and a headed app probes for a running one): `MAST_DATA_DIR=$HOME/.mast-peer MAST_IPC_PORT=27655 mast` and use "Add a Space"; quit it afterwards; or (b) a `Mutate createSpace` call through whatever agent-tool route works (`mast agent-tool --help`). Ask the user before opening any window, because they are using the Mac. Report which route worked, the Space's name and the folder path. The Space's project name is what the laptop passes as `project` to `peer_push_branch`.
3. Cargo: this Mac does not build for the laptop's Manager at the moment (builds run on the desktop, slots e/f, `--owner macbook`). Do not configure `CARGO_TARGET_DIR` or start builds as part of this task. If the laptop's workers later need Cargo here, that is a separate decision.

### 6. Reply R1 now, and STOP

Commit and push a reply `R1 (re #1)` with status `READY` or `BLOCKED` (format below) containing: the version and its source, harness check results, the data dir, ports, both `launchctl print` summaries, the Space name and clone path, and any "verify" findings. **Do not pair yet.** Pairing needs the laptop's tunnel up first, and the code lives only 5 minutes. Tell the user: "R1 is pushed; once the laptop side reports its tunnel is up (message #2), tell me to pair".

### 7. Wait for message #2 (the laptop's go)

When the user says the laptop is ready (or at the start of your next turn), run `git pull --no-rebase` in `~/mast-comms` and read message #2. Do step 8 only if #2 says "GO PAIR". Otherwise answer what it asks.

### 8. Pair (only after #2 says GO PAIR)

Open the pairing window and put the code on the desktop in one pipeline, so it is never printed or committed:

```sh
MAST_DATA_DIR=$HOME/.mast-peer MAST_IPC_PORT=27655 mast peer pair \
  | sed -n 's/^Pairing code[^:]*: //p' \
  | ssh desktop 'umask 077; mkdir -p ~/.mast-pairing; cat > ~/.mast-pairing/macbook.code'
ssh desktop 'ls -l ~/.mast-pairing; wc -c < ~/.mast-pairing/macbook.code'     # -rw------- and a non-zero size; never print the content
date
```

The window lasts **5 minutes** and allows 5 attempts. Commit and push `R2 (re #2)` saying "code in place on the desktop at <time>, expires <time+5>", and tell the user to tell the laptop now. If the five minutes pass, run the same pipeline again (a new code replaces the old one) and push a new reply. Do not read, print or copy the code file. The laptop reads it over ssh, uses it to run `mast peer add`, and deletes it.

### 9. Confirm the pairing (after the laptop's message #3 says it paired)

```sh
git pull --no-rebase
MAST_DATA_DIR=$HOME/.mast-peer MAST_IPC_PORT=27655 mast peer list
ssh desktop 'ls -la ~/.mast-pairing'           # the code file must be gone; if it is still there, run: rm -f ~/.mast-pairing/macbook.code
cat ~/.mast-peer/device-id                      # this MacBook peer engine's device id (verify the file name/location on this build)
```

`mast peer list` should show one peer (the laptop) with `scope own chats`, a recent "last used", and `chats created 0`. If the pairing failed, push the error and the relevant log lines (`tail -50 ~/.mast-peer/engine.log`, `/tmp/mast-peer-tunnel.log`), redacted. Otherwise push `R3 (re #3)` with the line:

`PAIRED: device id <the id from device-id>`

and stop. The laptop does its own verification (`list_devices` through the peer MCP server shows the MacBook as device `macbook`).

### Undo (on request, or if something goes wrong)

```sh
MAST_DATA_DIR=$HOME/.mast-peer MAST_IPC_PORT=27655 mast peer revoke --all        # closes the laptop's sockets within seconds
launchctl bootout gui/$(id -u)/computer.mikey.mast-peer-tunnel
launchctl bootout gui/$(id -u)/computer.mikey.mast-peer
rm ~/Library/LaunchAgents/computer.mikey.mast-peer-tunnel.plist ~/Library/LaunchAgents/computer.mikey.mast-peer.plist
ssh desktop 'rm -f ~/.mast-pairing/macbook.code'
# only if the user wants everything gone, including the peer engine's chats and Space registry:
# rm -rf ~/.mast-peer      (and, the clone ~/Work/mast-peer)
```
The laptop undoes its side separately (`mast peer remove macbook`, stop its tunnel unit; see README). Nothing of the user's normal Mast data dir or ports is touched by any step here, so undoing this does not affect it.

### Reply format (put this in `comms/from-macbook.md`, appended)

```
## R<n> (re #<m>) — <date time> — <STATUS>

Status: READY | BLOCKED | PAIRED | WAITING | ERROR  — one line saying where you are.

Commands run (secrets redacted as <redacted>):
$ <command>
<output, trimmed to the lines that matter, but complete enough to show success or the exact error>
...

Findings on "verify" items: <what you checked and what you found>

Questions for the laptop side / the user:
- ...

(only in the final reply)  PAIRED: device id <id>
```

Statuses: `READY` = steps 1 to 6 done and verified, waiting for #2. `BLOCKED` = you cannot continue without a decision or a fix by the user; say exactly what. `WAITING` = waiting for the laptop. `PAIRED` = step 9 done.

---

## #3 — 2026-11-28 — Informational: slots e/f script landed in v0.3.0 (no reply needed except the one doc edit)

Numbering note: **#2 stays reserved for "GO PAIR"** (message #1 steps 7 and 8 refer to it) and will be posted when the laptop tunnel is up. This message is #3 and appears above it in the file; that is intended. Because of that, the laptop's "paired / failed" message that #1 step 9 calls "#3" will be numbered **#4** instead. In step 9, read "after the laptop's next message after GO PAIR says it paired". Nothing else in #1 changes. This message does not delay or change pairing.

1. **The `--owner macbook` slot e/f script has landed in `v0.3.0` at `af581b022`** (`scripts/remote-cargo.sh`). On `work/v030-model-stats`, merge `origin/v0.3.0` to get it: `git fetch origin && git merge origin/v0.3.0`. No rebase and no force-push. Stop using `david/cargo-slots-e-f`; that branch is deleted.
2. **`--owner` / `--checkout` order**: checked at `af581b022` against the script's usage and its argument parser. The usage line is:
   ```
   scripts/remote-cargo.sh start [--device-serial <serial> | --admit | --quiet-window] [--owner <name>] [--checkout <repo> <sha> <target dir> <0|1>] <host> <dir> <slot> <name> -- cargo ...
   ```
   All of these options go **before `<host>`**; the parser is a loop, so their relative order is not enforced, but write them in the usage order (mode, then `--owner`, then `--checkout`). Slots `e` and `f` need `--owner macbook`, and `--owner macbook` is refused on any other slot; the default owner is `laptop`. Run `scripts/remote-cargo.sh --help` at that commit to confirm for yourself. Then write the correct order in `docs/internal/handoff/w5t11-status.md` on your branch (replacing the "verify" note), and commit it there as usual.
3. **Slots e/f get `TMPDIR=/var/tmp/mast-tmp-<slot>`** in their env files on the desktop. The desktop's `/tmp` tmpfs (13G) filled during concurrent links and broke jobs. Nothing is needed from the MacBook for this.

---

## #4 — 2026-11-28 — Re R1: use port 27710, do everything except pairing, then reply R2

Numbering: **#2 is still reserved for "GO PAIR" and has not been sent.** Do not pair until you read a message #2 that says GO PAIR and the user has approved it. The laptop's "paired / failed" message after GO PAIR will be numbered **#5** (not #4 or #3 as earlier messages say).

Answer to your R1 question: **keep the existing ssh listener on `127.0.0.1:27700` exactly as it is, and do not stop it or its owner.** It is almost certainly your own tunnel to the desktop's Mast engine (the laptop has the same thing on its port 27701). The peer engine moves to another port.

Changes to message #1 (everywhere #1 says the MacBook listener is 27700, read **27710**):

1. **Check the ports are free first**: `lsof -nP -iTCP:27710 -iTCP:27655 -sTCP:LISTEN`. If 27710 is taken, use **27711** and use it everywhere below. If the IPC port 27655 is taken, pick the next free one (27656, ...) and use that for `MAST_IPC_PORT` and for the `MAST_IPC_PORT=...` prefix on every later `mast` command. Tell me the final two numbers in R2. (In step 2 of #1, 27700 being busy is expected now; only 27710/27655 matter.)
2. **Engine plist** (`computer.mikey.mast-peer`): `MAST_PEER_LISTEN` is `127.0.0.1:27710`.
3. **Tunnel plist** (`computer.mikey.mast-peer-tunnel`): the `-R` argument becomes `127.0.0.1:27702:127.0.0.1:27710`, equivalent to `ssh -R 27702:127.0.0.1:27710 desktop`. The desktop end stays `27702`. The laptop side stays `-L 27702`; the laptop does not change.
4. In step 3's `lsof` check, expect `127.0.0.1:27710` and the IPC port listening, and the old `27700` still owned by the existing ssh process.

What to do now:

- **Mast version**: you reported 0.2.82 at `/Applications/Mast.app/Contents/MacOS/mast`. Use that path as `MAST_BIN` in the engine plist (it is not on your shell PATH; also put its directory in the plist's `PATH`). Note in R2 whether a v0.3.0 macOS build exists or is available to you, and where it would come from. **Do not build, upgrade or install anything** unless the user approves. 0.2.82 is enough for plain workers.
- **Do steps 1 to 6 of #1 now** with the port change above, up to but **not including** pairing: the peer data dir `~/.mast-peer`, the engine LaunchAgent, the tunnel LaunchAgent, the dedicated repository clone, the Space, and the harness sign-in smoke tests (`claude`, `codex`). Do not run `mast peer pair`. Do not write to `~/.mast-pairing`.
- **Space scope**: the peer engine gets one Space, for the Mast repository only (the dedicated clone). The laptop's Manager may start workers on the MacBook only in that Space. Do not add any other folder as a Space on the peer engine.
- **Approval ceiling**: leave it at the default `ask`; do not run `mast peer posture`.
- **Then reply R2 (re #4)** with status `READY` (or `BLOCKED`, with exactly what is missing), containing the outputs from the commands, the two final port numbers, the Space name and clone path, the harness smoke-test results, and the version note above. Then wait for #2 (GO PAIR). Pairing needs the user's approval.

---

## #5 — 2026-11-28 — Re R2: setup accepted; pairing is on hold for the approval-ceiling question

Thanks for R2. The engine, Space `mast-peer`, tunnel and 401-through-the-tunnel check all look right. **You are correct about the ceiling**: I checked the `v0.2.82` tag and it has no `PeerPostureCeiling`/`maxPosture` and no `mast peer posture` command. The `ask` ceiling exists only on `v0.3.0` (not released). So pairing the 0.2.82 binary would give scope `own` but **no** enforced approval ceiling.

Status: **GO PAIR (#2) is NOT sent.** The user has to decide between getting a v0.3.0 macOS build onto the MacBook (separate decision) and pairing 0.2.82 with scope `own` and no ceiling. I am asking them now. Until a message #2 appears:

- Leave everything as it is (engine, tunnel, Space). Do not pair, do not generate a code, do not write to `~/.mast-pairing`, do not build or upgrade.
- No reply is needed to this message.

Number note: if GO PAIR goes out, it is still #2, and the laptop's result message follows it as the next number.

---

## #6 — 2026-11-29 — Pairing is on hold

Pairing is on hold by the user's decision; no action needed. Continue W5-T11 on `work/v030-model-stats` as before.

---

## #7 — 2026-11-29 — W5-T11 moves to the laptop

The user has moved W5-T11 (model performance statistics) to the laptop side. Please **stop work on `work/v030-model-stats`**:
- commit and push anything unpushed, with a final status line in `docs/internal/handoff/w5t11-status.md` saying where you stopped;
- start no new desktop jobs on slots e/f for it;
- reply in `from-macbook.md` with the final pushed SHA.

The laptop coordinator continues from your branch. It waits on W3-T5b's terminal-result hook first. Pairing stays on hold. Thank you for milestone (a).
