#!/usr/bin/env bash
# UI overhaul screenshots (ticket T14, PLAN row R25): render every mockup page and key state in the
# three layouts, mast-light and mast-dark, at one commit, into one output directory with an index.
#
#   scripts/ui-overhaul-shots.sh [--sha <rev>] [--slot <a-e|auto>] [--out <dir>] [--only <group,...>]
#                                [--width 1440] [--compact-width 1280] [--list] [--index-only]
#
# Runs on the laptop and renders on the desktop: one `scripts/remote-cargo.sh start --admit --checkout`
# job at a time on one slot: --slot <a-e>, or --slot auto (default) to claim the first free slot
# (a-c, then d/e) and keep it; a busy slot is retried every 60 s. The D-25 gate
# (desktop-gate.sh --local) must pass before every start, on any slot.
# It never runs Cargo locally.
# Each job runs the ui_preview test (what scripts/ui-preview.sh wraps) with its MAST_PREVIEW_*
# switches passed as Cargo `--config env.*` values, so the job keeps remote-cargo admission.
# The commit must be on origin; the script fetches it into the desktop's ~/Work/mast first.
#
# Every group (one set of switches) is two jobs: Minimal and Guided at --width, Compact at
# --compact-width (the mockups draw Compact at 1280). Equal widths make it one job. The preview
# height is fixed at 900 px, so Compact renders at 1280 x 900, not the mockup's 1280 x 800.
#
# Output (--out, default ~/.cache/uio-shots/t14-dry; not /tmp, which the laptop wipes): <out>/raw/<group>-<layouts>/ (each run's sheets and manifest.json, as rendered),
# <out>/sheets/<page>/ (copies named by page and state), <out>/index.html (self-contained,
# with downscaled previews) and <out>/coverage.md (the table, gaps and job log).
# A finished job's raw directory is kept, so a re-run with the same --out resumes.
# Create <out>/STOP to stop before the next job (a desktop pause such as D-141/D-142/D-114).
set -euo pipefail

root=$(CDPATH= cd -- "$(dirname -- "$0")/.." && pwd)
cd "$root"

sha_arg=origin/work/mast-ui-overhaul
slot=auto
out=
only=
width=1440
compact_width=1280
list=0
index_only=0
while [ "$#" -gt 0 ]; do
    case "$1" in
        --sha) sha_arg=$2; shift 2 ;;
        --slot) slot=$2; shift 2 ;;
        --out) out=$2; shift 2 ;;
        --only) only=$2; shift 2 ;;
        --width) width=$2; shift 2 ;;
        --compact-width) compact_width=$2; shift 2 ;;
        --list) list=1; shift ;;
        --index-only) index_only=1; shift ;;
        -h|--help) sed -n '2,25p' "$0" | sed 's/^# \{0,1\}//'; exit 0 ;;
        *) echo "Unknown option: $1" >&2; exit 2 ;;
    esac
done
case "$slot" in a|b|c|d|e|auto) ;; *) echo "slot must be a-e or auto (D-73)" >&2; exit 2 ;; esac

# Coverage table: page | state | screen | switches ("-" for none) | option D flags: pane = the
# right pane is on screen, header = the chat header, item-page = Item page content (hosted by
# the Item tab), hover = the chat-header item hover card (no state shows it). Rows with the same switches
# render in one job. Keep docs/design/overhaul/README.md's page list and this table in step.
TABLE=$(cat <<'EOF'
01-workspace|Shell: rail, chat, Item pane (Compact: Item page main, chat dock, status bar)|chat|-|pane,header
01-workspace|Chat with a peer chat opened beside (⌘↩)|chat|MAST_PREVIEW_PEER_CHAT=fixture-design|pane,header
01-workspace|Chat Settings tab, project Manager|chat|MAST_PREVIEW_ITEM_MANAGER=1 MAST_PREVIEW_SETTINGS_TAB=1|pane,header
01-workspace|Chat on a work item|chat-item|-|pane,header
01-workspace|Running subagents in the chat|chat|MAST_PREVIEW_SUBAGENTS=1|pane,header
02-outline|Overview rail|overview-column|-|pane,header
02-outline|Rail row hover actions|overview-column|MAST_PREVIEW_HOVER_ROW=chat:fixture-design|pane,header
02-outline|View options menu|overview-column|MAST_PREVIEW_VIEW_MENU=1|pane,header
02-outline|Row menu with the Move under… pop-up (switch new, unbuilt until GO)|overview-column|MAST_PREVIEW_ROW_MENU=chat:fixture-design MAST_PREVIEW_MOVE_UNDER=1|pane,header
02-outline|Rail with Scheduled section|overview-column|MAST_PREVIEW_SCHEDULED=1|pane,header
02-outline|Pinned, Manager and pinned Manager rows|overview-column|MAST_PREVIEW_MANAGER=pinned|pane,header
02-outline|Attention chips|overview-column|MAST_PREVIEW_ATTENTION_CHIPS=1|pane,header
02-outline|Role stripes (D-68)|role-stripes|-|-
02-outline|Overview page|overview|-|-
02-outline|Keyboard shortcuts|outline-shortcuts|-|pane,header
03-item-page|Work item page|details|-|item-page
03-item-page|Item tab in the right pane|details|MAST_PREVIEW_ITEM_TAB=1|pane,item-page
03-item-page|Project page|details-project|-|item-page
03-item-page|Manager details|details-manager|-|item-page
03-item-page|Project coordination|project-coordination|-|item-page
03-item-page|Sections collapsed|details-collapsed|-|item-page
03-item-page|Artifacts list (pinned plan, results)|details|MAST_PREVIEW_ARTIFACTS=1|item-page
03-item-page|Tracker expanded|tracker-expanded|-|pane,header
04-needs-you|Needs you with origin chat tail|needs-you|-|-
04-needs-you|Worker approval and question in the rail|overview-column|MAST_PREVIEW_NATIVE_REQUESTS=1|pane,header
04-needs-you|Choose request with option cards|details|MAST_PREVIEW_REQUEST_OPTIONS=1|item-page
04-needs-you|Directive review card|needs-you-directives|-|-
05-dialogs|Start chat (prefilled)|start-chat-prefill|-|pane,header
05-dialogs|Start chat with worktrees|start-chat-worktrees|-|pane,header
05-dialogs|New work item|create-item|-|pane,header
05-dialogs|Hand off|handoff|-|pane,header
05-dialogs|Hand off with directives|hand-off-directives|-|pane,header
05-dialogs|Hand off, small window (800x400 body scroll)|hand-off-directives-small|-|pane,header
05-dialogs|Model selector|model-selector|-|pane,header
06-settings|Appearance (Layout chooser, no Style row)|appearance|-|-
06-settings|General|settings-general|-|-
06-settings|Accounts with quota caps|settings-accounts|-|-
06-settings|Token usage: Overview ledger|token-usage|-|-
06-settings|Token usage: Tools|token-usage-tools|-|-
06-settings|Token usage: Rules|token-usage-rules|-|-
06-settings|Token usage: Trends|token-usage-trends|-|-
06-settings|Token usage: Efficiency|token-usage-efficiency|-|-
06-settings|Token usage: Turns|token-usage-turns|-|-
06-settings|Space settings|space-settings|-|item-page
06-settings|Linear settings|linear-settings|-|-
06-settings|Workflow pack|workflow-pack|-|-
06-settings|Models for the Space|details-models-space|-|item-page
06-settings|Controls|controls|-|-
07-scheduled|Task table|scheduled|-|-
07-scheduled|Task table beside the rail|scheduled-beside-sidebar|-|-
07-scheduled|New-task editor|scheduled-task-editor|-|-
07-scheduled|Briefing index on|scheduled-tasks-briefing-index|-|-
08-review|Changes, expanded|changes-expanded|-|-
08-review|Changes, collapsed|changes-collapsed|-|-
08-review|Re-review|changes-rereview|-|-
08-review|Changes since last review|changes-since|-|-
08-review|Submit review after the check: 2 placed, 1 unplaced (switch new, unbuilt until GO)|changes-rereview|MAST_PREVIEW_SUBMIT_REVIEW=1|-
08-review|Walkthrough|walkthrough|-|-
08-review|Scope map|scope-map|-|-
08-review|Review launch dialog|chat|MAST_PREVIEW_REVIEW_LAUNCH=1|pane,header
09-artifacts|Plan with questions and contents rail|artifact|-|-
09-artifacts|Scheduled results artifact|artifact|MAST_PREVIEW_ARTIFACT_RESULTS=1|-
09-artifacts|Options artifact: option list and Compare (switch new, unbuilt until GO)|artifact|MAST_PREVIEW_ARTIFACT_OPTIONS=1|-
10-status|Command palette|palette|-|pane,header
10-status|Running chats popover with Builds|builds|-|pane,header
10-status|Running chats, full|running-full|-|pane,header
10-status|Running chats, full, scrolled to end|running-full-end|-|pane,header
11-directives-swarm-docs|Directive diff|directive-diff|-|-
11-directives-swarm-docs|Project Directives section|details-directives|-|item-page
11-directives-swarm-docs|Swarm (Active Leads, quota, matrix)|details-swarm|-|item-page
11-directives-swarm-docs|Living docs ledger|details-living-docs|-|item-page
11-directives-swarm-docs|Living docs as Item tab|details-living-docs|MAST_PREVIEW_ITEM_TAB=1|pane,item-page
EOF
)
# States in the mockups with no preview screen (listed in coverage.md, not rendered).
GAPS=$(cat <<'EOF'
09-artifacts|Options side by side (Compare draws HTML fragments in web views; the offscreen preview has none, so only the option list renders)
10-status|Menu bar item (a native AppKit menu, Linux tray menu; gpui never draws it, so it goes to the post-release Mac check, D-128)
EOF
)

group_of() { # switches -> stable group name
    if [ "$1" = - ]; then echo base; return; fi
    printf '%s' "$1" | sed -E 's/MAST_PREVIEW_//g; s/[^A-Za-z0-9]+/-/g' | tr 'A-Z' 'a-z' | sed 's/-$//'
}

groups=$(printf '%s\n' "$TABLE" | while IFS='|' read -r _ _ _ env _; do printf '%s\t%s\n' "$(group_of "$env")" "$env"; done | awk -F'\t' '!seen[$1]++')
screens_of() { printf '%s\n' "$TABLE" | while IFS='|' read -r _ _ screen env _; do if [ "$(group_of "$env")" = "$1" ]; then echo "$screen"; fi; done | awk '!seen[$0]++' | paste -sd, -; }

if [ "$list" = 1 ]; then
    printf '%s\n' "$groups" | while IFS=$'\t' read -r g env; do printf '%-36s %-60s %s\n' "$g" "$env" "$(screens_of "$g")"; done
    exit 0
fi

sha=$(git rev-parse --verify "$sha_arg^{commit}")
short=${sha:0:9}
out=${out:-$HOME/.cache/uio-shots/t14-dry}
mkdir -p "$out/raw" "$out/sheets"
log=$out/jobs.log

layout_sets="minimal,guided:$width compact:$compact_width"
[ "$width" = "$compact_width" ] && layout_sets="minimal,compact,guided:$width"

succeeded=$(find "$out/raw" -mindepth 2 -maxdepth 2 -name manifest.json | wc -l)
run_job() { # group switches layouts width
    local g=$1 env=$2 layouts=$3 w=$4
    local dest=$out/raw/$g-${layouts//,/-}
    if [ -f "$dest/manifest.json" ]; then echo "skip $g ($layouts): done"; return 0; fi
    if [ -e "$out/STOP" ]; then echo "STOP file present: not starting $g ($layouts). Remove $out/STOP and re-run to resume."; exit 3; fi
    local screens; screens=$(screens_of "$g")
    local home; home=$(ssh -o BatchMode=yes desktop 'printf %s "$HOME"')
    local icd=/usr/share/vulkan/icd.d/lvp_icd.x86_64.json
    local name cfg ph started=0 rc resp try
    while [ "$started" = 0 ]; do
        if [ -e "$out/STOP" ]; then echo "STOP file present: not starting $g ($layouts). Remove $out/STOP and re-run to resume."; exit 3; fi
        # --slot auto: claim the first free slot (a-c, then d/e when the D-25 gate passes) and keep it.
        local tries=$slot
        if [ "$slot" = auto ]; then tries="a b c d e"; fi
        for try in $tries; do
            if [ -e "$out/STOP" ]; then echo "STOP file present: not starting $g ($layouts). Remove $out/STOP and re-run to resume." | tee -a "$log"; exit 3; fi
            # The D-25 gate is checked before every start, on every slot.
            if ! ssh -o BatchMode=yes desktop '~/.local/libexec/mast/desktop-gate.sh --local 5' | tail -1 | grep -q free; then
                echo "gate busy: not starting on slot $try" | tee -a "$log"
                continue
            fi
            ph=$home/Work/mast-target-$try/ui-preview-home
            cfg=(
                --config "env.MAST_PREVIEW_SCREENS.value=\"$screens\"" --config "env.MAST_PREVIEW_SCREENS.force=true"
                --config "env.MAST_PREVIEW_LAYOUTS.value=\"$layouts\"" --config "env.MAST_PREVIEW_LAYOUTS.force=true"
                --config "env.MAST_PREVIEW_WIDTH.value=\"$w\"" --config "env.MAST_PREVIEW_WIDTH.force=true"
                --config "env.MAST_UI_COMMAND.value=\"scripts/ui-overhaul-shots.sh group=$g layouts=$layouts width=$w\"" --config "env.MAST_UI_COMMAND.force=true"
                --config "env.VK_DRIVER_FILES.value=\"$icd\"" --config "env.VK_DRIVER_FILES.force=true"
                --config "env.VK_ICD_FILENAMES.value=\"$icd\"" --config "env.VK_ICD_FILENAMES.force=true"
                --config "env.XDG_CONFIG_HOME.value=\"$ph/config\"" --config "env.XDG_CONFIG_HOME.force=true"
                --config "env.XDG_DATA_HOME.value=\"$ph/data\"" --config "env.XDG_DATA_HOME.force=true"
                --config "env.XDG_CACHE_HOME.value=\"$ph/cache\"" --config "env.XDG_CACHE_HOME.force=true"
                --config "env.XDG_STATE_HOME.value=\"$ph/state\"" --config "env.XDG_STATE_HOME.force=true"
                --config "env.XDG_RUNTIME_DIR.value=\"$ph/run\"" --config "env.XDG_RUNTIME_DIR.force=true"
                --config "env.DBUS_SESSION_BUS_ADDRESS.value=\"disabled:\"" --config "env.DBUS_SESSION_BUS_ADDRESS.force=true"
            )
            if [ "$env" != - ]; then
                for kv in $env; do cfg+=(--config "env.${kv%%=*}.value=\"${kv#*=}\"" --config "env.${kv%%=*}.force=true"); done
            fi
            name=uio-t14-$g-${layouts//,/-}-$try-$(date +%H%M%S)
            name=${name:0:120}
            echo "start $name on slot $try: screens=$screens switches=$env width=$w" | tee -a "$log"
            ssh -o BatchMode=yes desktop "mkdir -p '$ph/run' && chmod 700 '$ph/run'" 2>/dev/null || true
            rc=0
            resp=$(scripts/remote-cargo.sh start --admit --checkout Work/mast "$sha" "Work/mast-target-$try" 1 \
                desktop "Work/mast-wt-build-$try" "$try" "$name" -- \
                cargo test -p mast-ui --features snapshot --test ui_preview render_ui_preview "${cfg[@]}" \
                -- --ignored --nocapture --test-threads=1 2>&1) || rc=$?
            printf '%s\n' "$resp" | tee -a "$log"
            if [ "$rc" = 0 ]; then started=1; slot=$try; break; fi
            if ! printf '%s' "$resp" | grep -qE 'busy|MemAvailable|below the floor|jobs already run|is pruning'; then echo "start refused for $name; see $log" >&2; exit 1; fi
        done
        if [ "$started" = 0 ]; then
            echo "no slot free ($tries); retrying in 60 s" | tee -a "$log"
            for _ in $(seq 12); do [ -e "$out/STOP" ] && break; sleep 5; done
        fi
    done
    scripts/remote-cargo.sh wait desktop "$name" 90 >>"$log" 2>&1 || true
    local receipt; receipt=$(scripts/remote-cargo.sh receipt desktop "$name" 2>&1 || true)
    printf '%s\n' "$receipt" >>"$log"
    local manifest
    manifest=$(ssh -o BatchMode=yes desktop "grep -E '/manifest.json\$' /tmp/$name.log | tail -1" || true)
    if [ -z "$manifest" ] || ! printf '%s\n' "$receipt" | grep -q 'exit=0'; then
        echo "FAILED $name: $(printf '%s' "$receipt" | tr '\n' ' ')" | tee -a "$log"
        ssh -o BatchMode=yes desktop "tail -40 /tmp/$name.log" >"$out/raw/$g-${layouts//,/-}.failed.log" 2>&1 || true
        # A failure before any success is likely systemic (a bad command or environment): stop here.
        if [ "$succeeded" = 0 ]; then echo "first job failed; stopping. See $out/raw/$g-${layouts//,/-}.failed.log" | tee -a "$log"; exit 1; fi
        return 0
    fi
    mkdir -p "$dest.tmp"
    scp -q -o BatchMode=yes -r "desktop:$(dirname "$manifest")/." "$dest.tmp/"
    mv "$dest.tmp" "$dest"
    succeeded=1
    echo "done $name -> $dest" | tee -a "$log"
}

if [ "$index_only" = 0 ]; then
    ssh -o BatchMode=yes desktop "git -C ~/Work/mast fetch -q origin && git -C ~/Work/mast cat-file -e $sha^{commit}" \
        || { echo "desktop ~/Work/mast lacks $sha; push it to origin first" >&2; exit 1; }
    while IFS=$'\t' read -r g env; do
        if [ -n "$only" ] && ! printf ',%s,' "$only" | grep -q ",$g,"; then continue; fi
        for set in $layout_sets; do run_job "$g" "$env" "${set%%:*}" "${set##*:}"; done
    done <<<"$groups"
fi

# Index: copy sheets by page and state, check provenance, write coverage.md and index.html.
python3 -I - "$out" "$sha" "$layout_sets" <<PYEOF
import base64, html, io, json, os, re, shutil, sys
from PIL import Image
out, sha, layout_sets = sys.argv[1], sys.argv[2], sys.argv[3].split()
table = [l.split("|") for l in """$TABLE""".strip().splitlines()]
gaps = [l.split("|") for l in """$GAPS""".strip().splitlines()]
def group_of(env):
    if env == "-": return "base"
    g = re.sub(r"[^A-Za-z0-9]+", "-", env.replace("MAST_PREVIEW_", "")).lower()
    return g.rstrip("-")
problems, rows = [], []
for page, state, screen, env, flags in table:
    g = group_of(env)
    cells = []
    for s in layout_sets:
        layouts, width = s.split(":")
        d = os.path.join(out, "raw", f"{g}-{layouts.replace(',', '-')}")
        png = os.path.join(d, f"{screen}.png")
        if not os.path.exists(png):
            problems.append(f"missing: {page} / {state} ({screen}, {env}, {layouts})")
            cells.append((layouts, width, None)); continue
        m = json.load(open(os.path.join(d, "manifest.json")))
        if sha not in json.dumps(m):
            problems.append(f"SHA mismatch in {d}/manifest.json")
        if m.get("dirty"):
            problems.append(f"dirty checkout in {d}/manifest.json")
        slug = re.sub(r"[^a-z0-9]+", "-", state.lower()).strip("-")[:60]
        dst = os.path.join(out, "sheets", page, f"{slug}--{screen}--{layouts.replace(',', '-')}.png")
        os.makedirs(os.path.dirname(dst), exist_ok=True)
        shutil.copyfile(png, dst)
        cells.append((layouts, width, dst))
    rows.append((page, state, screen, env, flags, cells))
def thumb(path, w=720):
    im = Image.open(path).convert("RGB")
    im.thumbnail((w, w * 4))
    b = io.BytesIO(); im.save(b, "JPEG", quality=78)
    return base64.b64encode(b.getvalue()).decode()
h = [f"<!doctype html><meta charset=utf-8><title>UI overhaul shots {sha[:9]}</title>",
     "<style>body{font:14px system-ui;margin:24px;max-width:1600px}h2{margin-top:32px}"
     "figure{display:inline-block;margin:0 16px 16px 0;vertical-align:top}figcaption{color:#555}"
     "img{border:1px solid #ccc;max-width:720px}code{background:#f2f2f2;padding:1px 4px}.bad{color:#b00}</style>",
     f"<h1>Mast UI overhaul: every page, three layouts, light and dark</h1>",
     f"<p>Commit <code>{sha}</code>. Each sheet: rows are layouts, columns mast-light and mast-dark. "
     f"Minimal and Guided at {layout_sets[0].split(':')[1]} px; Compact at {layout_sets[-1].split(':')[1]} px; height 900 px.</p>"]
if problems:
    h.append("<h2 class=bad>Problems</h2><ul>" + "".join(f"<li>{html.escape(p)}</li>" for p in problems) + "</ul>")
page = None
for p, state, screen, env, flags, cells in rows:
    if p != page:
        page = p; h.append(f"<h2>{html.escape(p)}</h2>")
    h.append(f"<h3>{html.escape(state)}</h3><p><code>{screen}</code> {'' if env == '-' else '<code>' + html.escape(env) + '</code>'}{'' if flags == '-' else ' · option D: ' + html.escape(flags)}</p>")
    for layouts, width, path in cells:
        if path:
            rel = os.path.relpath(path, out)
            h.append(f"<figure><a href='{rel}'><img src='data:image/jpeg;base64,{thumb(path)}'></a><figcaption>{layouts} · {width} px · {rel}</figcaption></figure>")
        else:
            h.append(f"<figure class=bad>{layouts}: not rendered</figure>")
h.append("<h2>Gaps (no preview screen)</h2><ul>" + "".join(f"<li>{html.escape(a)}: {html.escape(b)}</li>" for a, b in gaps) + "</ul>")
open(os.path.join(out, "index.html"), "w").write("\n".join(h))
md = [f"# UI overhaul shots at {sha}", "", "| Page | State | Screen | Switches | Option D | Rendered |", "|---|---|---|---|---|---|"]
for p, state, screen, env, flags, cells in rows:
    ok = ", ".join(f"{l}{'' if c else ' MISSING'}" for l, _, c in cells)
    md.append(f"| {p} | {state} | \`{screen}\` | {'' if env == '-' else '\`' + env + '\`'} | {'' if flags == '-' else flags} | {ok} |")
md += ["", "## Gaps", ""] + [f"- {a}: {b}" for a, b in gaps] + ["", "## Problems", ""] + ([f"- {x}" for x in problems] or ["- none"])
open(os.path.join(out, "coverage.md"), "w").write("\n".join(md) + "\n")
print(os.path.join(out, "index.html")); print(f"{len(rows)} states, {len(problems)} problems")
PYEOF
