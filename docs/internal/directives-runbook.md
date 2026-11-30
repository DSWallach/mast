# Directives runbook

For the operator. The model, rules and protocol are in `docs/internal/directives.md`; the user's view is `docs/guide/directives.md`. This page covers what to do when something is wrong. Where this page and the code disagree, the code wins and this page is wrong. Everything below was written from the code and acceptance pages at `72c1076cb`, before any build existed. Checks that need a running build are marked **unverified**.

## Vocabulary

- **Retired set.** The superseded or expired directives of a project's scope that were ever in force (approved once, or sourced from a verified user message). A directive that was only ever proposed never enters it.
- **Delivery key.** Hash of the active directives and the retired set. A live chat is updated when it changes.
- **Copy.** A row saying "this directive's wording was copied to `<locator>`", recorded with `directive_record_copy` or by the import scan. A copy is retired by the device named on it, never by a peer.
- **Terminal.** The directive at the end of a `supersedes` chain. A copy's banner names it.

## 1. Diagnose a successor that acted on a retired rule

Work from the rule back to the chat. Stop at the first step that explains it.

1. **Identify the rule and the directive.** Find the retired wording in the transcript (`read_chat`). Find the directive: Directives section of the project, **Retired (N)**, or `directive_list {status: "all"}` from a chat.
2. **Was it really retired?** The old rule stays in force while its replacer is only **Proposed** (not in force), has lapsed, or was rejected. A row replaced by a **provisional** directive is retired, and un-retired if you **Undo** the replacer. An old rule that never entered the ledger (no import, never proposed) is not retired by anything. Run **Scan for directives**, or have a Manager propose it with `supersedes`.
3. **Was it ever in force?** If the old directive was only an agent proposal that you never approved, it is not in the retired set, so the Retired section never named it and copies of it are never touched (the `refused` reason says so). Approve it first if it ever mattered, then replace it.
4. **Is the directive in the successor's scope?** A directive scoped to one item (`scope: item`) applies only to that item and its descendants. A project-scoped directive applies to the whole project plus the Space root. A successor under another project does not see it. The Space-root set reaches every project.
5. **Did the successor get the block?** Open the successor's first prompt with `read_chat` and look for `<mast_directives`. Possible causes if it is missing:
   - the project has no directives in the set (the block is absent, by design);
   - the hand-off host does not advertise `directive-ledger-v1`, or a Codex or Cursor chat took no live update (check **Peers** below);
   - the set had more than 60 entries: nothing was recorded, the block was rendered from live views and the prompt says to call `directive_list`;
   - the project's `directives-overflow` notice is open (section 5).
6. **Was the retired wording listed?** The Retired section holds at most ten lines and, for a hand-off, only the directives retired since the predecessor started. A rule retired long before the predecessor started is not listed there, and what protects the successor is the replacement in **In force** plus the copy retirement. If the old wording lives in a copy that was never retired, that is step 7.
7. **Did a stale copy carry it?** Open **Open diff** for the directive and read the copy chips. The common carriers:
   - a memory note that was never recorded as a copy (nothing to retire; record it with `directive_record_copy`, or run the scan);
   - a copy in the state in section 4 (stuck);
   - a repository or artifact document that still holds the wording (the copy reads **doc owes an update**, and the owed line appears in the next hand-off prompt, but the document itself is unchanged until someone edits it);
   - a Work Outline instruction (stays until you approve the proposed edit);
   - a plan, a state document or a worker packet that Mast does not track. These are history: the successor is told to use them for facts and never for rules, and the check passes only if it obeys that.
8. **Is it a status record?** Decisions and Standing preferences of a Manager or Coordinator status are replaced in the seed only while the project has a directive in force. "Recent user requests" stay verbatim, as facts, and may read as orders.
9. **Prompt-following.** If the block was present, listed the wording as Retired, and the successor still acted on it, record it as a failure of the behaviour check (`directives-behaviour-check.md`) with the transcript, and attach the model and effort.

## 2. Read the ledger

**From the UI.** The project's **Directives** section lists In force, Provisional and Proposed rows with timers; **Retired (N)** lists the rest; **Open diff** shows the comparison with the last approved set and the copies per row. Each row's source says `David · <date>` (verified user message), a chat's short title (agent) or `import`.

**From a chat.** `directive_list {status?: "retired"|"all", topic?, workItemId?}` returns `{inForce, proposedNotInForce, retiredCount}`, with `retired` or `rejected` listed when asked. It scopes to the caller's item by default.

**Status is derived, never stored.** `resolve_directives` computes it at read time on every device:

1. An `approval` makes a directive approved, whatever a `rejection` says. Without one, a `rejection` makes it rejected. A `userMessage` source is provisional (in force) and confirmed 24 hours after creation. Anything else is proposed (not in force) and reads rejected with reason `unreviewed` after 7 days.
2. Each link of an approved or provisional directive retires its target, oldest source first. Links of proposed or rejected directives do nothing.
3. An explicit expiry, `itemCompleted` or an `at` time that has passed makes it expired. An expired directive keeps its targets retired. `commitLanded` fires only through `expireDirective`, and no merge hook writes it.

**Labels.** `D-<n>` is the Space's highest `seq` plus one at write time. Two offline peers can allocate the same number: the earlier row keeps `D-n` and the other reads `D-n.<first 4 id characters>`. A tool given an ambiguous label refuses and names the ids.

**Copy states.** Each copy carries one `retirement` value: `at`, `byDeviceId`, `outcome`, `reason`, `terminalId`, `terminalState`, `opId`. A restore writes `outcome: unknown` and is read as absent. Outcomes: `retired`, `owed`, `refused`, `missing`, `unrelated`, `changedDuringWrite`, `editedSinceRetire`, `orphanedDevice`, `dismissed`, `unsupportedKind`, `overCap`. The UI draws them as chips (section 4).

**Approved base.** `ListDirectives` returns `approvedBase {revisionId, generation, approvedAt}`, the latest revision of the project that the user approved. The diff view compares against it. After pure auto-confirms or with the skip-review switch on, no approval is recorded, so the diff lists older rows than the successor sees. This is known, harmless and wider than needed.

**The review card and notices.** One `directives:<projectItemId>` card per project; `directive-autoconfirm:<id>` and `directive-lapsed:<id>` notices; `directives-overflow:<id>`. All are FYI. The engine is the only closer of the card. If a card looks stuck open, the reason is a row that is still pending, so read the project's rows.

## 3. Reverse a retirement

Pick by the replacer's state.

| The replacer is | Do this | What follows |
|---|---|---|
| Provisional (cites David, under 24 hours) | **Undo** on the row. | The old rule is back in force. Each owning device restores its copies on the next pass. |
| Confirmed by the clock (24 hours passed, never approved) | **Undo**. A rejection is accepted after auto-confirm, because auto-confirm writes no approval. | Same. |
| Proposed or lapsed | Nothing to reverse: it never took effect. **Reject** it if you want it closed. | None. |
| Approved | **No supported undo.** Reject on an approved row is refused ("retire it instead"), and retiring the replacer keeps its targets retired, because an expired replacer does not bring the old rule back (the banner reads `superseded by D-9 (expired)`). State the old rule again in chat. The agent records it as a new directive that supersedes the replacer. | A new `D-n`, and the usual retire runs the other way. |
| An `import` or `instruction` row that no longer applies | **Retire** it. | The directive expires. Its copies are bannered as expired. |

**Copy restore, in order.** Restore runs index, note, row: the `MEMORY.md` line from the stored original, then the note's marker and banner stripped exactly, then the row's `retirement` cleared. A crash between steps is finished by the next pass. A restore that is refused (a root no longer allowed, an unreadable note) keeps its `refused` claim with a reason and tries again; only a note that is gone clears it.

**A late replay is harmless.** The retire operation re-resolves the directive when it applies, so a delayed retry after a reversal cannot retire again. Retire, restore and retire again are three distinct writes.

**Documents.** A copy that was already updated to the replacement's wording reads `retired` and is owed the inverse edit when you reverse: a delta `directive-restored:<id>` ("D-m is back in force: restore ..."). It clears when the directive retires again or you **Dismiss** it. Nothing reads the document again to clear it.

**Instructions.** If you already approved the proposed instruction edit, a reversal does not revert it. The pending proposals of the chain are rejected by the system; an approved edit stays, and a later retirement starts a new proposal.

## 4. A stuck copy

Find the chip in the diff view or the section and match it. The device that owns the copy does the work, so for a copy on another device read the row on that device.

| Chip | Meaning | Fix |
|---|---|---|
| **pending on `<device>`** | The owning device has not reconciled yet (offline, asleep, mid-pass). | Wait. It runs at startup, on a synced change and every 5 minutes. A device unpaired for good turns into **device not paired**. |
| **refused: `<reason>`** | The writer declined. Reasons include: the path is outside the allowed memory directories; a symlink, a directory or `MEMORY.md` as the note; over 256 KiB; a BOM, CRLF or non-UTF-8 file; `MEMORY.md` unreadable; the note's retirement was never in force. | Read the reason. For an outside path, move the note into the project's memory directory, or list its memory directory in the extra-roots file (below). A refused copy is looked at again on every pass and is written once the cause is gone. For a note that was never in force, approve the directive first, or leave it. |
| **unrelated** | The note neither matches the copy's recorded hash nor scores 0.35 against the directive's wording. The writer will not touch a note it cannot tie to the rule. | Fix the copy's locator (record a new copy against the right note) or ignore. |
| **missing** | The note is gone. The writer never creates a file. | Nothing. Record a fresh copy if the wording moved. |
| **changed while writing, will retry** | The note changed between read and write. | Wait for the next pass. If it repeats, something else is rewriting the note. |
| **edited since** | The banner or marker was changed after retirement, so the writer will not strip it. | Hand-edit the note. If the directive is back in force and you want the banner gone, remove the `status: superseded` family of keys under `metadata:` and the banner line, and put the original line back in `MEMORY.md` (its text is stored in `retiredIndexLine`). The next pass reads no marker and clears the copy. If the directive is still retired, put the marker and banner back exactly as written or the next pass will not recognise them. There is no Dismiss for this chip. |
| **device not paired** | The copy names a device that is not in the registry. | **Dismiss** (nothing is touched), or re-pair the device. |
| **N more not processed** (`overCap`) | A directive carries more than 32 copies. The extras are never processed, and are never looked at again even if earlier copies go away. | **Dismiss**, then edit those notes by hand or consolidate. Record fewer copies in future. |
| **doc owes an update** | A document still holds the wording. | Edit the document. The next pass clears the line when the wording is gone, or **Dismiss**. A `file:` document (outside the repository) is never read, so it clears only by **Dismiss** or a reversal. |
| **proposal pending in Proposed instructions** | An instruction edit or removal waits for you. | Approve or reject it in Needs you. A rejection reads `dismissed` at once and is not proposed again. A lapse (a proposal pending more than 7 days) is re-proposed once; a second lapse reads `dismissed`. |
| **unsupported kind** | The copy kind is newer than this engine, or an instruction follows a child template. | Update Mast on the device, or change the template's rule. |
| **peer cannot retire** | The owning device has no `directive-retire-v1` (section 6). | Update Mast there. |

**Extra memory roots.** A note outside `<home>/.claude/projects/<key>/memory/` for the Space's folder and its `.worktrees/*` is refused. To allow another directory, edit `directive-memory-roots.json` in the engine's data directory on the device that owns the notes. It is a JSON array of absolute paths, read on every pass, with no restart. Each entry must be an existing directory, is canonicalized, and a note in it is written only if its parent is named `memory`, it is a regular `*.md` file that is not `MEMORY.md` or a symlink, and it relates to the directive. A malformed file is ignored whole, and relative entries are dropped. `<key>` is the absolute path with every character outside `A–Z a–z 0–9 -` replaced by `-`.

**Known gaps** (accepted, not fixed):

- A crash after a note is bannered and before the row is written, with the directive reversed before the next start, leaves the banner. No row exists to prompt a restore. Remove the banner and the `SUPERSEDED` hook in `MEMORY.md` by hand.
- A restore whose `MEMORY.md` cannot be read (CRLF, BOM, symlink, over the size cap) restores the note but skips the index, so the index line may keep its `SUPERSEDED` hook. Fix the file and edit the line by hand.
- A pass handles at most 64 copies. Copies that stay stuck are visited in rotation, so one stuck copy does not starve the others, but a large backlog takes several passes.

## 5. A directives-overflow notice

The notice reads "The directive list is too long to show in full. Consolidate it." with the cause in its detail, for example "N preferences were collapsed into a count", "N proposals were not shown", "the rules and decisions alone pass the limits" or "The set has N entries, over the 60 a revision can record, so none was recorded". There is one per project (`directives-overflow:<projectItemId>`); a repeat with other counts is ignored.

A block shows at most 40 entries and 6,000 characters: the oldest in-force preferences collapse into a count, then proposals are cut with a count, and Retired is capped at ten lines. Rules and decisions are never dropped.

What it means: successors still see every rule and decision, but not the whole list. A directive set over 60 entries cannot be recorded as a revision at all, so the successor's prompt tells it to call `directive_list`.

Fix:

1. Open the project's Directives section and count what is in force, provisional and proposed.
2. **Reject** or let lapse proposals nobody needs, **Retire** directives that have finished their purpose, and merge overlapping rules into one directive that supersedes the others.
3. Re-check the notice. It closes when the engine has nothing left to report; the next hand-off or live update re-evaluates it.

The Manager's role budget (Tracker item `3c14da06`) is separate from this cap. If a Manager's role seed runs over budget while a project holds many directives, tell the coordinator, because Rev 7 §9.8 asks for the two to be checked against each other and this page does not resolve it.

## 6. Peers without the capabilities

Two capability strings gate the feature on a peer:

| Capability | Gates | Without it |
|---|---|---|
| `directive-ledger-v1` | Reading the ledger, reviewing, the envelope's directive section (version 2) and live updates | The Directives section reads "Update Mast on that device". A hand-off or live update to a chat hosted there gets a system message instead of an in-place revision, or no directive block at the envelope level. A forward to it fails with "Update Mast on that device". |
| `directive-retire-v1` | `DismissDirectiveCopy`, `DismissOwedUpdate`, `ImportDirectives` forwarded to the device, and that device's copy retirement | Its copies read **peer cannot retire**, and a forwarded action fails with "Update Mast on that device". The Retired section in successors' prompts is the only fallback for those copies. |

A device advertises these in `capabilities::CURRENT`, which the engine stamps at boot. The UI reads them to choose "Update Mast on that device" and "peer cannot retire"; whether `list_devices` prints them is **unverified**. A peer that never advertised them runs an older build. Update it. There is no setting that turns a capability off.

Things that stay local by design: `SetDirectiveAutoAccept` is local-only and has no peer path, and copies are only ever written by the device named on them. Peers converge on the same status by running the same resolver on the same synced rows, so a skew of clocks can briefly make one device read provisional and another confirmed. It settles when each device's clock passes the instant.

## 7. Replay and restart reference

These are the outcomes the acceptance pages agreed. Use them to tell a bug from expected behaviour.

- A retried review call (same operation id) is a no-op. A repeat approve or reject is a silent skip.
- Concurrent approve and reject on two devices converge to approved. Two edits converge to the last writer by HLC.
- The card's create operation id derives from the sorted ids of the pending rows, the newest creation time and the previous card id while it is still in the 50-request window. A conflict on create is read as "already created". A pass that skipped a create is never cached as clean.
- A user who resolves a card suppresses a re-raise only until a newer row arrives. Resolutions written by the engine never suppress.
- A hand-off records one set revision when the mint key changed. A replay or a racing hand-off writes one row.
- An import is idempotent. A rule you rejected is never imported again; a rule that lapsed unreviewed returns at the next epoch.
- A restart mid-retire is finished by the next pass: note, then index, then row.
