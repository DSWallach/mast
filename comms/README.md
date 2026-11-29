# comms/macbook: a git mailbox between the thinkpad laptop and the MacBook

The laptop (`thinkpad`, Linux) and the MacBook cannot reach each other directly. Both can reach the desktop over `ssh desktop`. This branch, `comms/macbook`, lives in the desktop's repo (`desktop:Work/mast`, a non-bare repo whose checked-out branch is something else) and is the mailbox. It is also pushed to GitHub (`origin`) as a backup; the desktop copy is the one both sides use.

| File | Written by | Contents |
|---|---|---|
| `comms/to-macbook.md` | laptop side | numbered messages `#1`, `#2`, ... |
| `comms/from-macbook.md` | MacBook side | numbered replies `R1`, `R2`, ..., each citing the message it answers |

Two files, one writer each, so the two sides append to different files and merges stay trivial.

## Rules

1. **Fetch before you write.** `git pull --no-rebase` (or `git fetch` then `git merge`) first, so your number is the next one.
2. **Append only.** Add a new block at the end of your own file. Never edit, reorder or delete an earlier block, including your own. A correction is a new message that cites the old one.
3. **Plain push.** `git push`. Never `--force`, never `--force-with-lease`. If the push is rejected: `git fetch`, `git merge` (the other side only touched the other file, so this is clean), `git push` again.
4. **Commit messages** describe the content ("MacBook reply R2: tunnel up, listener running"). No tool or agent names.
5. **Never write to your side's file anything that you would not paste in a public issue.** See "No secrets" below.
6. **How a message is noticed.** There is no polling loop and no watcher. The MacBook agent runs `git pull` in its comms clone (a) when the user says there is a new message and (b) at the start of each of its turns while pairing is in progress. The laptop agent does the same with `from-macbook.md`. The user is the bell: after pushing, tell the user "message #N is up", and they tell the other side.
7. Each block starts with a header on its own line, `## #<n>` for the laptop or `## R<n> (re #<m>)` for the MacBook, followed by a date, and the body. Number blocks consecutively from 1 in each file. A reply may answer an older message, or say `(re: none)` when it is unprompted.

### Using the branch

MacBook (once):

```sh
git clone --branch comms/macbook --single-branch desktop:Work/mast ~/mast-comms
cd ~/mast-comms && git config user.name "<your name>" && git config user.email "<your email>"   # if not set globally
```

MacBook (each time): `cd ~/mast-comms && git pull --no-rebase`, read `comms/to-macbook.md`, append to `comms/from-macbook.md`, then:

```sh
git add comms/from-macbook.md && git commit -m "MacBook reply R<n>: <one line>" && git push
```

The first clone sets the upstream, so a plain `git push` goes to `desktop:Work/mast` `comms/macbook`. Do not push to the desktop's other branches, and do not check this branch out inside `desktop:Work/mast` itself (git would then refuse pushes to it).

Laptop: the worktree `~/Work/mast-wt-comms-macbook` holds the branch. The laptop repo has no named remote for the desktop, so use the URL: `git pull --no-rebase desktop:Work/mast comms/macbook`, then `git push desktop:Work/mast comms/macbook`. The GitHub backup is `git push origin comms/macbook` (laptop side does this, occasionally).

## No secrets in git, ever

Pairing codes, tokens, ssh keys and passwords never go in this branch, in a commit message, or in a pasted command output. Redact them as `<redacted>` in `from-macbook.md`.

Out-of-band route for a short secret (the Mast pairing code):

1. The sender writes it on the desktop into a mode-600 file in a mode-700 directory, over ssh, without echoing it: `ssh desktop 'umask 077; mkdir -p ~/.mast-pairing; cat > ~/.mast-pairing/<name>'` with the secret on stdin.
2. The receiver reads it over ssh straight into the command that needs it: `ssh desktop 'cat ~/.mast-pairing/<name>' | <command that reads stdin>`.
3. The receiver deletes it right after use: `ssh desktop 'rm -f ~/.mast-pairing/<name>'`. The sender or receiver confirms with `ssh desktop 'ls -la ~/.mast-pairing'` (the file is gone).

Or the user copies the secret by hand between the two machines. Either way a Mast pairing code expires after 5 minutes (5 attempts) and a used code is dead, so the exposure is small, but treat it as a credential.

## Laptop side: tunnel unit (DRAFT, not installed, not started)

For the MacBook pairing described in `to-macbook.md` #1. The laptop is the controlling side (A) and the MacBook is the driven side (B). The MacBook's engine listens on its own loopback, and the MacBook keeps a reverse tunnel `desktop:27702 -> MacBook:27710 (changed from 27700 by message #4: the MacBook already has a tunnel on 27700)` running. The laptop forwards its own `27702` to that desktop port. The laptop stays on `27701` for the desktop's own pairing; the two tunnels are separate units.

`~/.config/systemd/user/mast-macbook-tunnel.service`:

```ini
[Unit]
Description=SSH tunnel to the MacBook's Mast peer listener (localhost:27702 -> desktop 127.0.0.1:27702 -> MacBook 127.0.0.1:27710)
After=network-online.target

[Service]
ExecStart=/usr/bin/ssh -N -o BatchMode=yes -o ExitOnForwardFailure=yes -o ServerAliveInterval=30 -o ServerAliveCountMax=3 -L 127.0.0.1:27702:127.0.0.1:27702 desktop
Restart=always
RestartSec=10

[Install]
WantedBy=default.target
```

Install and start (only after the MacBook reports its tunnel up, and with the user's go-ahead): `systemctl --user daemon-reload && systemctl --user enable --now mast-macbook-tunnel`, then `ss -ltn | grep 27702`. Note the local listener exists as soon as the unit runs, even while the MacBook half is down; a connect then fails or closes at once. That is the signature of "MacBook tunnel not up", not of a broken laptop unit.

Laptop pairing, after the MacBook's `PAIRED`-ready reply and the code file on the desktop (see `to-macbook.md` #1, step 8):

```sh
ssh desktop 'cat ~/.mast-pairing/macbook.code' | mast peer add macbook ws://127.0.0.1:27702
ssh desktop 'rm -f ~/.mast-pairing/macbook.code'
mast peer list                                    # macbook ws://127.0.0.1:27702 last poll Ns ago: ok
mast agent-tool list_devices --json '{}' --peer macbook      # verify the exact subcommand/flags; should list the MacBook
claude mcp add --scope user mast-macbook -- ~/.local/bin/mast mcp --peer macbook
codex mcp add mast-macbook -- ~/.local/bin/mast mcp --peer macbook
```

Undo (laptop): `mast peer remove macbook`, `claude mcp remove mast-macbook`, `codex mcp remove mast-macbook`, `systemctl --user disable --now mast-macbook-tunnel && rm ~/.config/systemd/user/mast-macbook-tunnel.service`. The MacBook side revokes the pairing as in `to-macbook.md` #1.
