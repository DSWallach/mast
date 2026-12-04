# Worker rules for the Mast UI overhaul

Read this before you start. These rules are in force, and the plan is `docs/plans/ui-overhaul/PLAN.md`.

## Hard rules
- **No Cargo on the laptop.** Never run `cargo`, `rustc`, `clippy` or `nextest` locally, not even `cargo check` or `cargo fmt`. For formatting, run `rustfmt --edition 2021 <file>` directly; it is not a build. Every build and test runs on the desktop.
- **SSH** only with `ssh -o BatchMode=yes desktop`. Never `ssh fedora`, which is the laptop itself.
- **Git** pushes go to `origin` only. Never push to the `fedora` remote. Push only your own `work/uio-*` branch. Never push `work/mast-ui-overhaul` or `main`; the Manager merges.
- **Commits** are plain: no `Co-Authored-By`, no "Generated with", no agent names in the author or the message. Use the existing git identity. Write short imperative messages in the repo's style.
- **Scope**: change only what your ticket needs. Other UI work is landing in parallel, so keep diffs tight and avoid drive-by reformatting.
- **GUI**: never start a nested compositor or a GUI app on the laptop.

## Desktop builds (D-25 gate)
1. Check the gate first, using the live D-25 gate script on the desktop:
   `ssh -o BatchMode=yes desktop '~/.local/libexec/mast/desktop-gate.sh --local 30'`
   The desktop counts as busy when CPU is above 190% of its 12 cores (95% of its 24 threads; I/O wait counts as idle) or memory is above 75%. If it's busy, wait a few minutes and check again. Never fall back to the laptop.
2. Push your branch to origin, then make the desktop see the commit:
   `ssh -o BatchMode=yes desktop 'git -C ~/Work/mast fetch -q origin <your-branch>'`
3. Start on a free slot under the D-73 slot policy:
   - Use slots a, b and c by default; their targets are on /mnt/rust-builds.
   - Use slot d or e when /mnt/rust-builds lacks disk, or (D-75) whenever a, b and c are all busy and CPU and memory pass the gate. Their targets are on /home.
   - Never use slot f.
   - Report any refusal on d or e to the Manager with the exact text.
   ```
   sha=$(git rev-parse HEAD); s=a; name=uio-<ticket>-<what>-$(date +%H%M%S)
   scripts/remote-cargo.sh start --admit --checkout Work/mast $sha Work/mast-target-$s 1 desktop Work/mast-wt-build-$s $s $name -- cargo nextest run -p mast-ui --no-fail-fast
   scripts/remote-cargo.sh wait desktop $name 60
   scripts/remote-cargo.sh receipt desktop $name
   ssh -o BatchMode=yes desktop "tail -80 /tmp/$name.log"
   ```
   `slot <s> busy` means another job holds the slot, so try the next one. Names are single-use.
4. Before handing in, run per-crate checks only (policy of 2026-12-03, David via the Masts Manager):
   - `cargo clippy -p mast-ui -p mast-ui-driver --all-targets -- -D warnings`, once with and once without `--features snapshot`;
   - `cargo nextest run -p mast-ui -p mast-ui-driver`;
   - your ui-flow scenarios and previews.
   If your ticket touches crates outside mast-ui, mast-ui-driver and mast-theme, also run those crates' tests (and `-p mast-theme` if you touched it). If you change a `pub` signature in mast-ui, grep the other crates for callers (apps/mast-gallery is one) and run `cargo clippy -p <that crate>` too; the per-crate checks miss broken callers elsewhere. Changes to `crates/engine/src/rpc.rs` still need `cargo nextest run --workspace`. Don't run the full-workspace nextest or clippy yourself: the Manager runs them once, at integration, before each fast-forward of the feature branch.
5. Release priority: when the Manager says a release's checks have desktop priority, submit no new desktop jobs until told. Jobs already running finish; never kill anything.

## UI previews
Read `.claude/skills/mast-ui-render/SKILL.md` and `docs/internal/ui-preview.md`. `scripts/ui-preview.sh` wraps `cargo test -p mast-ui --features snapshot --test ui_preview render_ui_preview -- --ignored` and passes its options as `MAST_PREVIEW_*` environment variables.
- Run the preview through remote-cargo, so it keeps admission, by passing the variables as Cargo config: `... -- cargo test -p mast-ui --features snapshot --test ui_preview render_ui_preview --config 'env.MAST_PREVIEW_SCREENS="chat"' ... -- --ignored`. Read `scripts/ui-preview.sh` to get the exact variable names and values.
- The output goes to `~/Work/mast-target-<slot>/ui-preview/...` on the desktop. Copy the images back with `scp -o BatchMode=yes desktop:<path> /tmp/uio-shots/<ticket>/`.
- Publish the light-only sheet with the `artifact_publish` MCP tool (kind `image`), with the branch and short SHA in the title. Then open it yourself and check it against the mockup in `docs/design/overhaul/`.
- An interactive change needs a `scripts/ui-flow.sh` scenario. If you can't run it, say so explicitly in your report. Don't fake evidence.

## Documentation
Update the section of `docs/design/overhaul/IMPLEMENTATION.md` for your REQs: what is built, where it lives, how the layouts differ, and any deviation from the mockup with its reason. Add a changelog fragment if the repo uses them; look in `changelog.d/` or similar, and follow the pattern.

## Final report (your last message)
Give your branch, full head SHA, base SHA, the tests run with their remote-cargo names and pass/fail counts, the preview artifact links, the files changed, any deviations, and open questions. If a test fails and you couldn't fix it, say so plainly.
