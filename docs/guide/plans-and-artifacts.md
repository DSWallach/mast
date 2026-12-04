# Plans and artifacts

Agents can publish plans, diagrams and option comparisons, and you read them in Mast instead of scrolling a chat. They are called artifacts. The format agents use is in [planning-artifact-conventions](../planning-artifact-conventions.md).

## Publishing

An agent calls `artifact_publish` with a file (Markdown, HTML, Mermaid, an image, or an options set) and a title. Mast stores it with the work item, in `.mast/artifacts/<item>/` under the project's checkout (kept out of git through `.git/info/exclude`), and links it in the chat. Publishing again with the same title adds a revision. An agent can pin one as the item's plan. Ask for one with a prompt like "Plan this, publish it as an artifact, and put the open decisions in as questions."

## Promoting to the repository

**Promote to docs/plans/** copies the current revision to `docs/plans/<file name>` in the project's checkout. It is left uncommitted and never overwrites a different file; a changed copy is written as `<name>-2`, `-3` and so on. The copy is a snapshot: it does not follow later revisions, and the artifact stays the source of truth. In the Mast repository itself, plans live in Mast artifacts: `docs/plans/` and `docs/design/` are listed in `.gitignore`, so a promoted copy stays a local, untracked file. Tracked design notes that predate artifacts live under `docs/internal/plans/`.

## Keeping documents current

Only `ARCHITECTURE.md`, `CONTEXT.md`, `README.md`, `CHANGELOG.md`, `docs/**/*.md` and the files under `.mast/artifacts` are tracked. `.zeron` directories, and paths outside the repository, never are.

Two further checks use no model. They are built into the engine but not yet started automatically: a later release step wires them to turn ends and wave boundaries. After a turn, a change to a public Rust item runs `cargo doc --no-deps`, and a document whose `file:` link (with an optional `:line`) or `mast-artifact:` link no longer resolves is reported; if `cargo doc` could not run, the check says so instead of passing. When a wave ends or at the 80 percent status checkpoint, the consolidation pass reviews what workers and checkpoints claimed: a note naming a file that is not in the diff is corrected or dropped, a "tests passed" claim needs a passing build log, and friction that two or more workers report with the same tool or script, backed by a commit or test that still exists, is promoted into `.mast/artifacts/<project>/project-memory.md` (at most 200 lines and 8 KB, one rule per line). When the workers used different providers, Mast also proposes the rule as an instruction once.

Mast watches the repository documents a project keeps (`docs/mcp.md`, `ARCHITECTURE.md` and the like) against the code they describe. Each tracked document has watch globs. When a change lands through the merge queue that touches a watched path without also changing the document, the document is marked **owed an update**, and stays so until a commit that changes it lands. Landing `crates/mcp/src/tools/**` without `docs/mcp.md` owes `docs/mcp.md`. A document that names a tool, command or file that no longer exists is marked **drifted**; the check reads backticked references and costs no model tokens. A change that needs no document update can be recorded as exempt, with a reason.

Owed and drifted documents, and worker notes queued for a document, are carried to the next Manager across a hand-off: see [Orchestrating](orchestrating.md).

## Questions

A plan can hold question cards. Each has an id (`Q-1`), the question, and optionally an example and what it blocks.

- Every **blocking** question becomes its own Required Action on the item. The other open questions roll up into one "N open questions in <plan>" action.
- Answer in the card, or from the Required Action. Mast sends your answer to the chat that published the plan, marks the card answered and resolves the action. It does not edit the plan file. The agent applies your answer and publishes a new revision.

## Comments

On an HTML or Mermaid artifact, use **Comment on selection**, or **Pick element** to comment on a box or a node. The **Comments** panel lists them. If the thing you commented on is gone in a later revision, the comment shows as Outdated.

## Revisions and compare

When a plan has changed since you last looked, a chip says "Updated since you last viewed · rev 2 → 3". Click it to compare. Markdown compares side by side with changed blocks tinted. HTML, Mermaid and images compare side by side with synced scroll, plus **Highlight changes** (a pixel diff) and onion skin.

## Options and picking

An options artifact shows alternatives. **Side by side** puts 2–4 of them in equal columns that scroll and zoom together. Click **Pick this** on one, with an optional note. Mast tells the chat, resolves the related Required Action, and you can **withdraw** the pick.

## Reading

- Zoom: `⌘=`, `⌘−`, `⌘0`, or pinch. Zoom is remembered per artifact.
- Find: `⌘F`, then `⌘G` and `⇧⌘G`.
- Sections: a rail lists the headings once there are three or more. `⌥↑` / `⌥↓` jump between them.

## Try it

1. In a chat on an item, ask: "Plan how to add a dark mode toggle. Publish it as an artifact with two blocking questions."
2. Open the link. Check the two question cards and the new Required Actions.
3. Answer one in the card. Answer the other from Required Actions.
4. Ask the agent to apply your answers and republish.
5. Click the "Updated since you last viewed" chip and look at the compare view.
