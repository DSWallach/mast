# UI preview

Run from any Mast checkout on macOS with a Metal device, or on Linux (see [Linux](#linux)):

```sh
scripts/ui-preview.sh --light-only --screens chat
scripts/ui-preview.sh
scripts/ui-preview.sh --themes github-light,github-dark --screens chat,details --layouts minimal,compact,guided
```

The command renders the chat shell, outline and item details, walkthrough, Settings → Appearance, and controls. It always includes `mast-light` and `mast-dark`; `--themes` (or `MAST_PREVIEW_THEMES`) adds comma-separated built-in theme IDs. `--screens` and `--layouts` restrict the selection; their environment equivalents are `MAST_PREVIEW_SCREENS` and `MAST_PREVIEW_LAYOUTS`. Mast has one style, so there is no style option. Screen IDs are `chat`, `details`, `artifact`, `walkthrough`, `handoff`, `builds`, `appearance`, `controls`, and `components`. `builds` renders the chat shell with the running-chats popover open on the Builds panel: one running build, two queued (`queued #1`, `queued #2`; only `queued #2` also shows on a sidebar row, because the `queued #1` chat is in the Failed state and failed chats keep their own label), a recent pass and a recent failure with its log expanded. `settings-accounts` renders the Accounts page's Quota caps section, scrolled to the end: per-provider hard-cap sliders with the 85% cap marker on each headroom bar, the Soft and Freeze steppers and Save. `scheduled-task-editor` renders the new-task editor scrolled to its lower controls. `scheduled-tasks-briefing-index` renders the task list with the briefing index switch on. The `components` screen shows every style/layout pair side by side in each selected theme. Style IDs are `default`, `industrial`, and `horizon`; layout IDs are `minimal`, `compact`, and `guided`. Unknown selections fail rather than silently using a fallback.

The command prints a contact sheet for each screen and an index under `$CARGO_TARGET_DIR/ui-preview/<branch>-<sha7>-<timestamp>-<suffix>/` (default: the checkout's `target`). Rows are layouts, columns are themes, and each cell has a GPUI-rendered label. Sheets are capped at 4096 pixels per side. The render is offscreen and does not open an app window or capture the screen.

`--light-only` (or `MAST_PREVIEW_LIGHT_ONLY=1`; `"lightOnly": true` in a server request) renders `mast-light` alone: one column, so each sheet is a single full-width light image with no dark cell. It cannot be combined with `--themes`. **Use it for every preview shown to David** (his rule, 2026-11-23: one image, Mast light only), and select one screen and one layout (`--screens chat --layouts minimal`) so the sheet is one cell. Publish that sheet, not `index.png` or a hand-cropped grid. Use the default light-and-dark sheet only to check dark-theme changes yourself.

Set `MAST_PREVIEW_WIDTH` to a value from 320 to 4096 to render a different window width (default 1440 pixels). The height remains 900 pixels.
Set `MAST_PREVIEW_HARNESS=codex` to render the chat fixture with Codex instead of Claude Code.
Set `MAST_PREVIEW_ASSISTANT=1` to add a scheduled personal assistant to the chat fixture. With `--screens overview-column`, also set `MAST_PREVIEW_OUTSIDE_SPACE=1` to show the Mast Manager and Current session cards when both chats are outside the selected Space. Set `MAST_PREVIEW_MAST_MANAGER` to `on`, `info`, `current`, `off` or `none` to preview the Mast Manager card enabled, enabled with its info icon's digest card open, enabled while its chat is the open chat (the "Mast Manager · Current" badge), turned off, or on with no chat.
`--screens settings-general` renders Settings → General with the Mast Manager row; `MAST_PREVIEW_MAST_MANAGER` picks `on` (the default, with a holder), `off`, `none` (on with no chat) or `change` (the holder with "Change chat…" open).
Set `MAST_PREVIEW_REVIEW_LAUNCH=1` with `--screens chat` to open the branch review launch dialog on the merge-gate model, or with `--screens space-settings` to show the saved review launch defaults.
Set `MAST_PREVIEW_CONTEXT_PROFILES=1` with `--screens space-settings` to open the Space settings **Context profiles** panel with compiled slices per role and token counts, or `MAST_PREVIEW_CONTEXT_PROFILES=editing` to also open the `.mast/AGENTS.md` and `.mast/context.toml` editor.

With `--screens details`, set `MAST_PREVIEW_QUEUE=1` to render an item of a project with a work queue (its Add/Remove queue row), or `MAST_PREVIEW_QUEUE=project` to render the project's own Work queue section. `MAST_PREVIEW_QUEUE` also queues three items in the Tracker fixture, so the Tracker screen shows its Queue and "Not queued" rows.
With `--screens tracker-expanded`, set `MAST_PREVIEW_TRACKER_CLEANUP=open` to open the Cleanup section (below the Queue and its "Not queued" rows), or `MAST_PREVIEW_TRACKER_CLEANUP=many` to open it with twelve repeated "queue check" chats on a container, one running and one with an open Required Action. `MAST_PREVIEW_TRACKER_CLEANUP=confirm` is `many` with the Clean all confirmation open. Combine it with `MAST_PREVIEW_QUEUE=1` to see the section under a populated Queue.
With `--screens details`, set `MAST_PREVIEW_REQUEST_OPTIONS=1` to render the item's Required Actions with one Choose request: option cards with consequences, a recommended pick and a long Markdown note.
With any details screen (for example `--screens details-living-docs`), set `MAST_PREVIEW_ITEM_TAB=1` to draw it as the right pane's Item tab, on the pane fill.
With `--screens details`, set `MAST_PREVIEW_RESYNC=1` to render a project whose documentation re-sync is ready for review: the Re-sync button, summary, evidence, plan diff, Apply and Decline.
With `--screens details`, set `MAST_PREVIEW_APPROVAL_RULE=1` to open the Space approval-rule editor with environment and executable fields populated.
With `--screens details`, set `MAST_PREVIEW_APPROVAL_LEDGER=1` to open the Space root's Approvals view with its **Every request** list above the aggregated rows.
With `--screens details`, set `MAST_PREVIEW_APPROVAL_CARD=1` to add an approval-rule proposal card for a pinned script, with synthetic content: the rule, the pin notice, a sourced-file warning with "and N more", a cut script preview and the agent's note. The text is a hand-written copy of the layout in `proposal_detail` (`crates/engine/src/approval_commands.rs`), so update it when that layout changes.
With `--screens details`, set `MAST_PREVIEW_ARTIFACTS=1` to seed the item's Artifacts list with a pinned plan, two scheduled results and a newer ordinary artifact, to check their order.
With `--screens chat`, set `MAST_PREVIEW_ITEM_MANAGER=1` to make the chat's item a project with a handed-off Manager, and add `MAST_PREVIEW_SETTINGS_TAB=1` to open the Settings tab, which shows the Manager settings and hand-off log at their defaults. Use `MAST_PREVIEW_ITEM_MANAGER=chain` instead to give that Manager a two-entry fallback chain. `MAST_PREVIEW_SETTINGS_TAB=1` alone shows a plain chat's Settings tab.
With `--screens artifact`, set `MAST_PREVIEW_ARTIFACT_RESULTS=1` to open a scheduled task's results artifact and check its header role chip.
With `--screens overview-column`, set `MAST_PREVIEW_PINNED=overview` to seed a pinned chat. `MAST_PREVIEW_PINNED=always-visible` instead pins a chat under a nested item with its project collapsed and "Pinned items are always visible" on.
With `--screens overview-column`, `MAST_PREVIEW_PINNED=handoff` starts with a local pin on the previous Manager and runs sidebar reconciliation with an automatic hand-off completion. Overview renders the resulting pinned successor.
With `--screens overview-column`, set `MAST_PREVIEW_NATIVE_REQUESTS=1` to show a worker command approval and a worker question in Needs You.
With `--screens overview-column`, set `MAST_PREVIEW_INSTRUCTION_PROPOSALS=1` to show a pending Space instruction proposal in Needs You.
`model-selector` renders the chat with the model selector popover open on a Claude catalog. Set `MAST_PREVIEW_MODEL_SELECTOR=reported` for a chat whose last turn reported a 1M window (Context Window reads 1M), `new-chat` for the new-chat canvas, `window` to also open the Context Window choices beside the popover, or `window-250k` for the same with 250K chosen. The screen is Claude only: it replaces the catalog and picks Opus 5.5 even when `MAST_PREVIEW_HARNESS=codex`. Unset, the chat has reported no window and Context Window reads "Default" in the row and chip, and "Default (set by Claude)" in its choices.
With `--screens handoff`, set `MAST_PREVIEW_HANDOFF_SOLO=1` to render a handoff without workers.
The directive scenes use fixed data and a fixed clock, so countdowns read the same on every run: generation 7 approved, now at 9, with D-21 confirming on the clock, D-22 an agent proposal, D-7 replaced by D-3, D-12 expired, D-5 changed and fourteen rows carried. `needs-you-directives` renders the Needs you panel with the project's directive review card. `directive-diff` renders the diff view of that project: the table with copy states and Dismiss, "What the successor was told", and one "Which holds?" pair. `details-directives` renders the project page with the Directives section open (15 active, 2 provisional, 1 proposed, four rows and Show all 18, Retired (5) and the skip-review row) and the compact **Hand-off contents** line in Required actions. `hand-off-directives` renders the hand-off dialog with the directive block, its chips, rows and the checked **Accept all** checkbox. `hand-off-directives-small` renders the same dialog in an 800 by 400 window with paragraph-long directive text, to check that the dialog body scrolls between the title and the buttons, which stay visible. The stores of these scenes hold the data and never ask an engine.
`details-living-docs` renders a project page with the Living docs section open on a fixed ledger and a fixed clock: one drifted, two owed, one pending-review and two fresh rows, with the owed `docs/plans/v031.md` row chosen. The detail pane shows its D-35 owed update with Update… and Dismiss, the Exempt a commit form, watch paths, linked requirements and history. Guided also shows the Register form. The ledger never asks an engine.

`start-chat-worktrees` renders Start chat on an item whose Space resolves to a Git checkout: two worktrees are listed and validation has passed, so "Where it runs" shows its radios (new worktree, the existing checkouts, the Space folder). The scene fills in the engine's answers itself, since the preview has no engine.
With `--screens overview-column`, set `MAST_PREVIEW_ATTENTION_CHIPS=1` to show both attention chips. Combine it with `MAST_PREVIEW_WIDTH=600` to inspect narrow sidebar wrapping.
With `--screens overview-column`, set `MAST_PREVIEW_MANAGER=placeholder` (a project's Manager row before its first message) or `MAST_PREVIEW_MANAGER=chat` (the row with a Chat and model badge) to render the Manager row selected in the Work Outline. `MAST_PREVIEW_MANAGER=pinned` instead leaves the Manager rows unselected and pins `fixture-design` (the `w-api` Manager) and `fixture-tests`, so ordinary, pinned, Manager and pinned Manager rows render side by side. It also collapses `w-api`, whose pinned Manager stays visible.
With `--screens overview-column`, set `MAST_PREVIEW_SCHEDULED=1` to show the Overview sidebar with its Scheduled section under the outline: three tasks in a saved order, one whose latest run is Background and archived. `MAST_PREVIEW_SCHEDULED=pinned` collapses Scheduled with "Pinned items are always visible" on and the Weekly report pinned, so only it stays visible under the header.
With `--screens overview-column`, set `MAST_PREVIEW_ATTENTION_EMPTY=1` to show the Needs interaction filter with no matching chats and an empty Work Outline. Combine it with `MAST_PREVIEW_WIDTH=600` to inspect the wrapped empty-state hint in the narrow navigation overlay.

Each output directory contains `manifest.json` with the full Git SHA, branch,
dirty flag, host, command, effective selection and Mast environment. The renderer
reads Git provenance from its source checkout. Values are
recorded for `MAST_PREVIEW_*`; other `MAST_*` values are redacted because they can
contain credentials. Check `env.MAST_PREVIEW_SCHEDULED` for Scheduled Overview
fixtures. An Overview column render fails if the requested sidebar presentation
is hidden or overridden by the selected style.

The footer on each sheet and index shows the branch and short SHA, with
`-dirty` if tracked files differ from HEAD. The manifest records its height
separately from the cell dimensions. Component matrix sheets have their own
layout.

### Linux

`scripts/ui-preview.sh` renders the same previews on Linux through a surface-less Vulkan wgpu renderer (`gpui_wgpu::WgpuHeadlessRenderer`, selected by `gpui_platform::current_headless_renderer()`). The path is designed to open and contact nothing: no window, no X11 or Wayland connection, no GL/EGL, no D-Bus, and no write under `~/.config`, `~/.local` or `~/.cache`. A syscall trace of the chat preview on one Fedora host showed no sockets and no writes outside the target directory (apart from a write-mode open of `/dev/udmabuf` by the driver). The script unsets `DISPLAY`, `WAYLAND_DISPLAY`, `WAYLAND_SOCKET`, `DBUS_SESSION_BUS_ADDRESS` and `XDG_RUNTIME_DIR`, and points the four `XDG_*_HOME` variables at `$CARGO_TARGET_DIR/ui-preview-home` (kept between runs, so the Mesa shader cache stays inside the target directory).

It pins the lavapipe software driver (`mesa-vulkan-drivers`; the script finds `lvp_icd*.json` under `/usr/share`, `/etc` and `/usr/local/share`) so pixels are expected to match across hosts with the same lavapipe build, and a vendor driver cannot probe the system bus while the Vulkan loader scans it. The script also sets `VK_ICD_FILENAMES` to the same file for older Vulkan loaders. Set `VK_DRIVER_FILES` yourself to choose a different driver (the script then leaves both variables as given); the NVIDIA driver, for one, connects to `/run/dbus/system_bus_socket` when the loader scans it. Output paths and options are the same as on macOS: `scripts/ui-preview.sh --light-only --screens chat --layouts minimal` writes `$CARGO_TARGET_DIR/ui-preview/<branch>-<sha7>-<timestamp>-<suffix>/chat.png`.

The same fonts (bundled Geist) and grayscale text are used on both systems, so a Linux render is expected to lay out like the macOS one (the first chat comparison matched in layout, with RMSE 2.6%, and one warning glyph was blank on Linux); anti-aliasing and edge pixels differ between the Metal and Vulkan rasterizers. Treat a Linux sheet as layout and content evidence, not a pixel baseline: the Metal-baseline tests (`offscreen_snapshot`) stay macOS-only. The UI driver supports Linux with Bubblewrap and uses lavapipe for offscreen flow renders. `crates/ui/tests/linux_offscreen_render.rs` (run with `--ignored`) checks background, channel order, text and repeatability.

### Persistent preview server

Start `scripts/ui-preview.sh --serve /private/tmp/mast-preview` in the checkout.
Use a different request directory and Cargo target directory for each worktree.
The server owns that directory until stopped with Ctrl-C or by creating a file
named `shutdown` there. Submit one request at
a time by removing the previous `response.json`, writing JSON to a temporary
file, and renaming it to `request.json`:

```sh
python3 -c 'import json; from pathlib import Path; p=Path("/private/tmp/mast-preview"); (p/"response.json").unlink(missing_ok=True); q=p/"request.tmp"; q.write_text(json.dumps({"screens":["chat"],"layouts":["minimal"],"themes":[]})); q.replace(p/"request.json")'
```

Wait for `response.json`: it contains `manifest` and `rendererPid`, or `error`.
All four selection arrays are optional and use the one-shot defaults when
omitted; theme IDs add to the two standard themes. The server incrementally
checks the preview build on each request. It retains the renderer process and
headless windows while the executable and checkout provenance are unchanged, and replaces the
process after a rebuild or a provenance change. Each window size has its own Metal renderer; the fixtures and
style globals are reset per cell. A failed or interrupted request can leave
`request.inflight.json`; submit it again as a new request after checking the
response. This is a local development protocol, with one client and no queue.

On macOS the command must run **outside the Codex sandbox**: Metal and macOS services are unavailable inside it. An enabled matching approval rule can authorize the run; otherwise Codex workers must request an escaped run. Claude Code workers and the coordinator can run it directly.

For an enabled Codex approval rule scoped to the worktrees directory, the
snapshot test forms can share `argvPrefix` `['cargo', 'test', '-p', 'mast-ui',
'--features', 'snapshot', '--test']` and `commandRegex`
`^cargo test -p mast-ui --features snapshot --test (offscreen_snapshot|ui_preview)( |$)`.
The preview script has its own `argvPrefix` `['scripts/ui-preview.sh']` rule.
The scoped matcher accepts a leading `CARGO_TARGET_DIR="$PWD/target-clean"`;
other shell expansions still require approval.

## Interactive UI changes

Run the scenarios for the confirmed acceptance flows. Seed only engine data
through the world preset, then navigate and make changes through the UI.
Mark the assertions with the confirmed criterion IDs.

```sh
scripts/ui-flow.sh --publish crates/ui-driver/scenarios/scheduled-pins.yaml
```

Check the printed manifest verdict and full SHA. The run contains one light
storyboard per flow with a branch and SHA header. With `--publish`, the
command also writes a self-contained flow review fragment and prints the
arguments to pass to `artifact_publish`. Render-check the fragment in light
theme, publish it on the work item, and include the artifact link, manifest
location and tested SHA in the handoff.

## Single-screen styling changes

For single-screen styling changes, use this loop before handoff (also available as the `mast-ui-render` skill):

1. Render the affected screens and layouts with `scripts/ui-preview.sh --screens chat --layouts minimal`. For the image you publish to David, use `--light-only` with one screen and one layout. Keep the command and selections for the comparison. Use the headless renderer only; do not launch a GUI or capture the screen.
2. Inspect the sheet and crop important cells for closer review. Rows are layouts and columns are themes; use the dimensions of the printed sheet and divide by its row and column counts. For a cell at zero-based row `R`, column `C`, with height `H` and width `W`, use `sips --cropToHeightWidth H W --cropOffset $((R * H)) $((C * W)) sheet.png --out cell.png` (replace the variables with measured pixel values). Check the crop's dimensions and labels at native resolution. On macOS, `sips` can leave the original image unchanged when an offset crop ends exactly at the bottom or right edge; reduce that dimension by one pixel and check again.
3. Compare with the merge-base using the same renderer and selections. Create a detached comparison worktree at `git merge-base HEAD origin/work-outline-implementation`, and use a **separate** `CARGO_TARGET_DIR` for it. Copy the current preview script and `crates/ui/tests/ui_preview.rs` and `crates/ui/tests/ui_preview/` into that disposable checkout so both revisions use the same renderer, then run the same command there. If those fixtures require APIs absent at the base, report the comparison gap instead of silently switching renderers. Compare corresponding crops and check for unintended changes, especially Default/Minimal.
4. Check the manifest SHA and dirty flag against the checkout you intended to render. Review the result yourself. Publish the relevant sheet with `artifact_publish` as an image, and include the returned `mast-artifact:` link in Ready to merge. Describe the tested selections, comparison and any visual issues or gaps.

Do not share one target directory between worktrees: Cargo can reuse or overwrite build outputs across checkouts, and concurrent builds contend on locks. Keep each checkout's target separate, including the merge-base checkout.

## Inspector spike

Build a separate development executable with `cargo build -p mast --features dev-inspector`. Mikey can launch it with `target/debug/mast` from the checkout; do not launch it alongside the installed Mast against the same live profile. Press ⌘⌥⇧I to open the inspector, hover and click an element to select it, and toggle twice to pick another. It shows the element ID and construction location; for div elements it also shows bounds and the size, padding, corner, background and border style refinements. These are specified refinements, not necessarily computed values. It is read-only and does not persist changes. This feature and interaction have not been checked in a real window.

## Rust hot-patching spike

[Subsecond 0.7.10](https://docs.rs/subsecond/0.7.10/subsecond/) can redirect calls to patched functions and lists macOS support, but its documented integration needs a patching tool and runtime patch application. Its documentation currently says only the executable's tip crate is patched, and changes to struct layout require re-instancing or discarding state. Mast's views and components live in the separate `mast-ui` library, hold GPUI entities, and use process-global style state. Therefore the documented setup does not establish that an ordinary edit to a Mast view can safely update a running preview. A useful proof would put a leaf view in the tip crate, integrate patch delivery and invalidation, and prove an offscreen before/after render while preserving compatible state. This spike has not implemented or measured that proof. Dylib reloading has the same unresolved state and code lifetime boundary: GPUI entities and callbacks must not outlive unloaded code, and Rust layouts are not a stable plugin ABI. Treat hot-patching as experimental research, not an available preview speed-up.
