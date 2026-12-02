# Planning artifact conventions — v1.1

The contract between agents (the planning skill) and Mast for planning artifacts: plan documents,
diagrams, state machines, and option comparisons. Mast parses exactly what is described here;
anything else is shown as plain content. Design background: `plans/planning-artifacts-design.md`.

Version: **v1.1** (2026-10-14). v1.1 is additive over v1: `artifact_render_check` gained
`viewports`, `themes`, and layout warnings (section 3). Breaking changes bump the major version;
Mast keeps reading older versions.

## 1. Publishing an artifact

Everything the user should see is published; Mast never discovers artifacts by scanning folders.

- **Write the file anywhere you can write** (your worktree, a temp folder).
  - Any regular file on this device can be published (it is copied), except credential
    locations (`~/.ssh`, `~/.gnupg`, `~/.aws`, `~/.config/gh`, `~/Library/Keychains`, `~/.netrc`,
    `~/.docker/config.json`), `.env` / `.env.*` files, and files over 10 MB: refused with
    `artifact/denied`.
- **Publish it with the `mast-agent` tool:**

  ```
  artifact_publish {
    path:          "<file you wrote>",
    title:         "Receiving flow — plan",
    kind?:         "markdown" | "html-fragment" | "html-page" | "mermaid" | "image" | "options" | "decision-sheet",
    role?:         "plan" | "diagram" | "state-machine" | "comparison" | "doc",
    note:          "<one line: what changed in this revision>",
    pinAsPlan?:    true,
    idempotencyKey:"<stable per change; reuse on retry>"
  }
  → { artifactId, revision, url: "mast-artifact:<artifactId>", storedPath }
  ```

  - `kind` defaults from the file extension.
  - Mast copies the file into the work item's artifact folder
    (`<canonical checkout>/.mast/artifacts/<work item>/`) and records a revision. Later publishes of
    the same `title` and `role` on the same work item add revisions to the same artifact.
  - `storedPath` is where the canonical copy lives; read it there in later chats instead of
    rebuilding the artifact.
- **Link it** in your message with the returned URL: `[Receiving flow — plan](mast-artifact:<artifactId>)`.
  Never link a bare file path. Only the `mast-artifact:` scheme, the `data-mast-question` /
  `data-mast-anchor` attributes and `<canonical checkout>/.mast/artifacts/` are recognised; the
  older `zeron-artifact:` links, `data-zeron-*` attributes and `.zeron/artifacts/` are ignored.
- **Without the tool** (harnesses that have no Mast tools), link the file with
  `[title](mast-artifact:<path you wrote>)`; Mast registers it on first sight.
- **Existing files** (`work/`, `.local/`, earlier artifacts): publish them the same way; the first
  publish imports them as revision 1.

For a data-driven decision sheet, write JSON following [the schema](artifact-kit/decision-sheet-schema.md) and publish it with `kind: "decision-sheet"`. Keep row IDs stable across revisions. Mast validates the JSON and renders the sheet using the artifact kit. Mark a row `optional: true` only when its change may be omitted; required rows cannot be rejected. Read `artifact_get_decisions` before revising: accepted recommendations, answer overrides, and rejected optional changes have distinct meanings described in the schema.

## 2. HTML

- Write `<name>.fragment.html` containing body content only: no `<html>`, `<head>`, or `<body>`.
  Mast wraps it with its theme variables, a sandbox, and a content security policy.
- Optionally also write `<name>.preview.html`, a standalone page for viewing in a browser.
- Publish the **fragment**. A link to either file opens the rendered fragment.
- Scripts are allowed inside the sandbox. Network access is limited to the CDNs allowed by Codex's
  visualize policy; anything else fails and is reported by the render check.

### Responsive behaviour

The kit uses the `.mk-sheet` container width: flow lanes stack with downward arrows at narrow
widths, grids become one column, and tables scroll horizontally inside their cards. Add
`mk-lane-dense` to a lane with many or long steps so it stacks at a wider container width. Table cells
stay on one line by default; mark descriptive constraint or notes cells (including their header)
with `mk-notes` to allow wrapping. Keep short values together, for example `≤&nbsp;end_date`.
For identifiers, use `mk-id` and add `<wbr>` after `_` or `.` where a natural break is useful:
`<span class="mk-id">schedule_<wbr>version</span>`. WebKit can then break at those points;
`overflow-wrap: break-word` is the fallback for an otherwise unbreakable token.

## 3. Checking what you made

After creating or changing any visual artifact (HTML, Mermaid, image, options):

```
artifact_render_check {
  artifactId | path,
  viewports?: [{ width, height, label? }],  // default: [{800,800,"narrow"}, {1440,900,"wide"}]
  viewport?:  { width, height },             // one viewport; replaces the default list
  screenshots?: boolean,                     // default false: errors and warnings only, no images
  themes?:    ["light" | "dark", ...],       // default: the user's current theme only
  theme?:     "light" | "dark"               // one theme
}
→ { screenshots: [{ viewport, width, height, theme, png }],   // with screenshots: true; otherwise attached: false, no png
    screenshot,                                               // the first image (v1 field)
    errors: [...], warnings: [...], layoutWarnings: [...] }
```

- Every viewport is rendered in every theme, at most **4 images per call**. If you ask for more,
  the extra ones are dropped and `warnings` says so. Over MCP each image arrives as an image item
  preceded by a text label (viewport, size, theme). Images come back only with `screenshots: true`;
  without it the reply carries `errors` and `warnings` and `screenshotsOmitted` says so.
- For visuals, check **both themes at both default widths**: call
  `artifact_render_check { artifactId, themes: ["light", "dark"], screenshots: true }` (that is exactly four images).
- `errors`: JavaScript console errors, blocked resources, Mermaid parse errors, empty render.
- `warnings`: horizontal overflow, content outside the viewport, low-contrast text.
- `layoutWarnings` (v1.1): each is `{ kind, selector, textSample (at most 80 chars), viewport,
  theme }`, at most 50 per call:
  - `clippedText`: text in an element with hidden overflow or an ellipsis that is cut off.
  - `overlappingSiblings`: visible siblings whose boxes overlap by more than 20% of the smaller
    one (positioned overlays such as badges are skipped unless text overlaps text).
  - `narrowTextColumn`: a block of 3 or more lines averaging fewer than 2 words per line.
  - `widerThanParent`: a child wider than a parent that does not scroll.
  - `fixedWidth`: an authored fixed pixel width wider than the viewport.
- **Warnings are heuristics.** They miss real problems and flag fine layouts. Always look at every
  screenshot (pass `screenshots: true`), whatever the warnings say.
- Fix every error and every warning that is a real problem, call the check again, and look at the
  screenshots before you say the artifact is done.
- If it returns `renderUnavailable` (no Mast window on that device), say so instead of claiming
  the artifact was checked.

## 4. Open questions

### Markdown

One block per question:

```markdown
> [!question] Q-3 · Should receiving lines merge by MPN or by internal part number?
> blocking: true
> example: two lines for LM358 from different suppliers
> blocks: ENG-2690 data model; §4 Receiving flow
> status: open
```

- **Id:** `Q-<number>`, unique within the artifact and never reused or renumbered.
- **Fields, one per line, in any order:**
  - `blocking: true|false` (default `false`)
  - `example:` and `blocks:` (optional)
  - `status: open|answered|resolved`
- **Resolving:** when a question is settled, keep the block and set `status: resolved` with a
  `decision: <one line>` field. Do not delete resolved questions.
- **Answers arrive as messages** like: `Re: "Q-3: Should receiving lines merge by MPN?": By MPN`
  (the same shape as any Required Action reply). Mast records the answer on the artifact but does
  not edit your file: apply the decision to the document, set the block to `status: resolved`
  with `decision:`, and publish a new revision. `artifact_get_plan` lists unreflected answers as
  `answeredQuestions: [{id, answer, at, revision}]`, so you also see answers given while you were
  not running.
- **In Mast:** blocking questions each become a Required Action on the work item. Other open
  questions are summarised as one "N open questions in <plan>" action per artifact. Questions with
  no `Q-n` id cannot become actions or be answered: always give each one an id.

### HTML

```html
<div data-mast-question="Q-3" data-status="open" data-blocking="true"
     data-example="two lines for LM358 from different suppliers"
     data-blocks="ENG-2690 data model">
  Should receiving lines merge by MPN or by internal part number?
</div>
```

Resolved questions add `data-status="resolved" data-decision="<one line>"`.

## 5. Citations and claim status

Every factual claim about the system cites a source and says how sure it is.

| Status | Meaning |
|---|---|
| `measured` | you ran, queried, or read it directly in this work |
| `claimed` | a source says so (a doc, ticket, comment, person) and you did not verify it |
| `inferred` | your reasoning from other facts |
| `unverified` | stated without checking |

### Markdown

- **With a source:** a normal link whose *title* is the status:
  - `[orders.py:120](flagship/orders.py:120 "measured")`
  - `[#6265](https://github.com/Cofactr/flagship/pull/6265 "claimed")`
  - `[ENG-2690](https://linear.app/cofactr/issue/ENG-2690 "claimed")`
  - `[p95 latency](https://app.datadoghq.com/… "measured")`
- **Without a source:** an inline marker right after the claim: `{unverified}` or `{inferred}`.
- **Code locations** are `path:line` or `path:line-line`, relative to the repository root (for the
  Cofactr workspace: `ui/src/…`, `flagship/…`).

Mast recognises sources by URL: GitHub PRs, commits and files; Linear issues, comments and
projects; Datadog, Sentry and Metabase; anything else is shown as a documentation link.

### HTML

`<a href="…" data-claim="measured">…</a>`, and for unsourced claims
`<span data-claim="unverified">…</span>`.

## 6. Comparing options

- Write one fragment per option, all rendering the **same records**.
- Write a manifest and publish it with `kind: "options"`:

  ```json
  {
    "title": "Receiving table layouts",
    "question": "Q-2",
    "options": [
      { "id": "A", "label": "Dense grid",    "path": "receiving.option-a.fragment.html" },
      { "id": "B", "label": "Grouped by PO", "path": "receiving.option-b.fragment.html" }
    ]
  }
  ```

  Option paths are relative to the manifest. Publishing the manifest publishes the fragments with
  it.
- **Set a design width.** "Side by side" lays each option out at a fixed width and scales it down
  to its column, so two-column mockups and tables keep their real layout. Say what width each
  option was designed for, in px (default 1100, clamped to 320–4000): per option with
  `"designWidth": 1280` in its manifest entry, for all options with a top-level `"designWidth"`, or
  in the fragment with `data-mast-design-width="1280"` on any element. Order of precedence: entry,
  fragment attribute, top-level, 1100. Don't rely on the narrow column to reflow your layout.
- The user's pick arrives as `Picked option B for "Receiving table layouts": Grouped by PO`. If
  `question` is set, that question is resolved with the pick.

## 7. The plan

- Publish the work item's plan with `role: "plan"` and `pinAsPlan: true`. There is one plan per
  work item; pinning a new one unpins the old.
- At the start of every chat under a work item, call `artifact_get_plan {}`:

  ```
  → { artifactId, title, revision, storedPath, content, openQuestions, unverifiedClaims,
      answeredQuestions }
  ```

  With no plan on your own item, the nearest ancestor's pinned plan is returned with
  `inheritedFromItemId` (a Lead reads the project plan this way), and `livingDocs` lists the
  project's Living Doc rows you may read. The search stops at the project root, and
  `context_read_slice` follows the same fallback. An inherited plan is read only: revising it
  belongs to the item named by `inheritedFromItemId`, and publishing with `pinAsPlan` here would
  pin a separate plan on your own item. With no plan anywhere, `artifactId` is `null` and a `note` explains why. If a plan exists on your own item, work from it and update it (publish a new revision) rather than writing a new
  one.
- Mast shows the work item's linked Linear project next to the plan. Syncing plan content into
  Linear is the skill's job (for example with the `linear` CLI); Mast does not write to Linear.

## 8. Stable anchors

Give diagram nodes and major HTML sections an `id` or `data-mast-anchor="<name>"`. User comments
attach to these anchors and survive later revisions; elements without anchors attach by position
and may be marked outdated after a revision.

## Comments on HTML and Mermaid artifacts

Users can comment on parts of an HTML or Mermaid artifact in Mast. Give sections, headings, cards
and diagram nodes a stable `id` (or `data-mast-anchor="..."`) and keep it across revisions, so a
comment stays attached when the text around it changes; without one it falls back to the quoted
text and goes *outdated* once that text is gone. Call `artifact_get_plan` to read the open
`comments` (each has its anchor and quoted text), address them in the next revision, and pass their
ids as `addressedComments` (for example `["C-1", "C-3"]`) to `artifact_publish`; they are then
marked resolved.

## Artifact component kit

Use kit classes; no inline colours. The fragment host supplies the stylesheet in light and dark themes, including compare panes. Wrap content in `mk-sheet`. See `docs/artifact-kit/gallery.fragment.html` for all variants and `decision-sheet-example.fragment.html` for a complete sheet.

```html
<h2 class="mk-section">Models</h2>
<div class="mk-chips"><span class="mk-chip mk-added">+ added</span></div>
<span class="mk-status mk-decided">✓ decided</span>
<div class="mk-legend"><span><b class="mk-marker mk-changed">~</b> changed</span></div>
<div class="mk-card"><div class="mk-card-header">Model</div>Content</div>
<table class="mk-table"><tr><th>Field</th></tr><tr><td><span class="mk-marker mk-added">+</span> name</td></tr></table>
<div class="mk-diff"><div class="mk-added">added</div><div class="mk-removed">removed</div><div class="mk-context">context</div></div>
<table class="mk-table"><tr><td class="mk-yes">✓</td><td class="mk-no">—</td><td class="mk-question">?</td></tr></table>
<div class="mk-grid"><div class="mk-card">Grid item</div></div>
<div class="mk-lane"><div class="mk-step mk-ui"><strong>UI</strong>Save</div><span class="mk-arrow">→</span><div class="mk-step mk-api">POST</div></div>
<figure class="mk-screenshot"><div class="mk-screenshot-placeholder">Screenshot</div><figcaption>State</figcaption></figure>
<div class="mk-callout">Warning</div>
```

Chip variants: `mk-added`, `mk-changed`, `mk-removed`, `mk-open`, `mk-decided`, `mk-neutral`; use the same variants on `mk-status`. Flow step kinds: `mk-ui`, `mk-api`, `mk-db`, `mk-event`, `mk-effect`, `mk-none` (dashed). Use `mk-flow` around a lane, `mk-fan` for parallel steps, `mk-screenshots` for tiles, and `mk-mono` for identifiers. Tables use `mk-table` for schemas, matrices, validation and permissions.
