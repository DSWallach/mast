# Daily Briefing — P1 design

Status: design for review. No code. Inputs: [P0 intake](p0-intake.md), `docs/guide/scheduled-tasks.md`, `docs/mcp.md` (`briefing_read`), `crates/engine/src/briefing.rs`, Manager-UI's Space-status briefing (`mast-mui-t15: crates/ui/src/overview/space_briefing.rs`, `docs/design/roles/space-manager/index.html`), registry sync (`docs/internal/registry-sync.md`), artifacts contract (`crates/proto/src/artifacts.rs`), `Space` and `Device` (`crates/proto/src/entities.rs`), scheduled-task types (`crates/proto/src/scheduled_tasks.rs`).

Mockups: [`docs/design/daily-briefing/index.html`](../../design/daily-briefing/index.html). Each page is drawn in the Minimal, Compact and Guided layouts and in light and dark.

Directives that apply: D-79 (Daily Briefing is its own project; one global briefing plus one per Space; per-Space opt-in; fed by scheduled tasks; reuse space-status), D-82 (a task can be attached to a Space on another device; Space-less tasks are not global by default; A, E and H belong to the MacBook work Space), D-54 (HTML mockups first, then screenshot approval), and the UI-overhaul colour rule (role accent stripes only on chat and work-item rows).

---

## 1. Problem

David has about 17 logical scheduled tasks (P0 §2). Most are domain feeds (Linear, GitHub, Slack, Codespaces, calendar, waiting sessions); one is a synthesis (B, the PA summary); three are Mast ops jobs (P, Q, R). Today he reads each result separately: in the run chat, through `briefing_read` in a chat, or in the task's Run history. Nothing tells him in one place:

- what each Space's tasks found this morning, and what needs his call;
- which expected runs did not happen (failed, late, missing, skipped or paused) and why;
- what his work Space, which lives only on the MacBook, reported, when he is on the laptop.

## 2. Requirements

| # | Requirement | Source |
|---|---|---|
| R1 | One **global** briefing across all Spaces, plus one briefing **per Space**. | David (D-79) |
| R2 | A Space's briefing is **opt-in** and off by default. | David (D-79) |
| R3 | Fed by David's **scheduled tasks**. | David (D-79) |
| R4 | David **attaches each task to a Space himself**, including a Space homed on **another device**. Space-less tasks are **not** global by default. A, E and H → MacBook work Space. | David (D-82) |
| R5 | Reuse what fits from **space-status**. The work lives in the Daily Briefing project. | David (D-79) |
| R6 | Failed, late, missing, skipped and paused runs are shown, never silently left out. | P0 §5, Q7 |
| R7 | Quiet one-line results do not flood the page. | P0 §3 (report-01) |
| R8 | Rich report bodies (markdown with inline HTML) render safely. | P0 §3 (report-02) |
| R9 | Works when the Space's home device is asleep: show the last synced edition, labelled as such. | Lead |
| R10 | History: a day picker, with editions that stay stable after the artifacts change. | Lead |
| R11 | Mockups follow D-54 and the overhaul colour rule (no coloured side rails on briefing panels). | D-54, D-68/D-72 (proposed) |

Out of scope for P1–P4: waking sleeping devices, moving tasks between devices, enforcing dependencies between schedules (the scheduler does not do this today; see scheduled-tasks guide "Missed runs"), Notion writes, and a new mandatory report format.

## 3. What exists vs what is new

| Piece | Exists today | Reused how | New |
|---|---|---|---|
| `Results: <task>` artifact contract | Yes. Background runs must publish one revision per run, or the run is **Failed**. Each revision is stamped with its task identity (`run_provenance`). | It is the feed. | Nothing mandatory. Lenient parsing of an optional header (§6). |
| `briefing_read` / `briefing::read` | Yes. Returns the newest stamped revision per task, `runAt`, `contentAvailable`, and `needYou`. 128 KB for one task, 32 KB each for several. | The assembler calls the same lookup (`BriefingQuery` + a scope) and inherits provenance and the content caps. | A `BriefingScope` for "tasks bound to briefing X" (§7), and a way to read a **pinned revision** rather than only the newest one. |
| `BriefingKind::ManagerStatus` (Manager-UI) | On the Manager-UI branch. | Source for an optional **Space status** section (§8.4). | Nothing. The section reads it with the existing kind. |
| Space-status briefing view (`space_briefing.rs`) | On the Manager-UI branch: a kicker, a greeting that counts asks, a summary, numbered ask cards with action buttons (`ask_message`), and per-project rows with tone edges. | Visual language and view-model pattern (`briefing_view` is pure; tests pin the copy). Ask cards and the greeting are lifted as shared components. | Section rows instead of project rows. **Tone edges are replaced** by a status badge (§10). |
| Scheduled task: schedule, `timezone`, `grace_minutes`, `enabled`, `deleted`, `Once` | Yes (`ScheduledTaskDraft`, `TaskSchedule`). | Used to compute expected runs (§9). | Nothing. |
| `ScheduledRun.state` (`Completed`, `Failed`, `Skipped`, `Interrupted`, `Cancelled`, …), `detail`, `results.artifact_id` and `revision` | Yes. | Section outcome and failure reason. | Nothing. |
| Required Actions raised by Background runs | Yes, one per task, updated per run and resolved by a successful run. | Shown as **asks**, and used to dedupe body asks (§11). | Nothing. |
| `Space.device_id` (immutable owning device) | Yes, synced through the registry. | The Space's **home device**. | Nothing. |
| `Device.last_seen_at` and registry presence | Yes. | "MacBook last seen 22:41". | Nothing. |
| Registry rows (per-field LWW, current state only) | Yes (`reg1/`). | Transport for the new synced records. | New row kinds: `briefingSettings`, `briefingBinding`, `briefingFeed`, `briefingEdition` (§7). |
| Artifact content | Lives on the owning device. Other devices read it with the forwardable `ArtifactContent` RPC; `contentAvailable=false` when it cannot. | **Open full report** goes through this path. | Nothing. |
| Scheduled-task definitions | Live in the execution device's profile. The Scheduled tasks page reaches them through that device (device picker). Only order and pins sync as registry rows. | — | The binding and a small schedule summary must sync, so other devices can compute expected runs (§7.2). |

## 4. Concepts

- **Briefing**: a page with a scope, either `Global` or `Space(homeDeviceId, spaceId)`. A Space briefing exists only when the Space has opted in.
- **Binding**: which briefing a scheduled task feeds. One per task, set by David in the task editor. The default is **None**.
- **Feed record**: what one task contributed to one edition day: the runs, their outcomes and a bounded digest of the newest result. The **execution device** writes it.
- **Edition**: one briefing for one local day in the briefing's timezone. The **home device** assembles it for a Space briefing; each **viewing device** assembles it for the Global briefing.
- **Section**: one row per bound task in an edition. A **headline section**, when one is chosen, is drawn first and open.
- **Ask**: something that needs David. It is either an open Required Action from a bound task (authoritative), or a `## Needs your call` item parsed from the body (a soft ask).

## 5. Data model

Types are given in Rust-ish notation. Wire fields are camelCase, and every non-identity field decodes when absent, as in `work_outline.rs`.

```rust
enum BriefingScope { Global, Space { home_device_id: String, space_id: String } }

/// Per Space (row key = spaceId) or the single Global row (key = "global").
/// Synced registry row kind `briefingSettings`. Written by any device; the Space's
/// home device is the one that acts on a Space row.
struct BriefingSettings {
    scope: BriefingScope,
    enabled: bool,                    // Space: default false (opt-in). Global: default true once any binding exists.
    timezone: Option<String>,         // IANA. Space: None ⇒ home device tz. Global: None ⇒ viewing device tz.
    ready_by_minutes: Option<u16>,    // local minutes after midnight; None ⇒ latest expected run + grace (see §9.3)
    headline_task_id: Option<TaskRef>,
    include_space_status: bool,       // Space only; default true when a Space Manager exists
    include_in_global: bool,          // Space only; default true
    retention: Retention,             // Days7 | Days30 (default) | Days90 | Forever
    needs_you_cards: AskCardMode,     // Off | RequiredActionsOnly (default) | AllAsks
    updated_at: i64,
}

/// A task identified across devices. The task id is only unique per execution device.
struct TaskRef { device_id: String, task_id: String }

/// Synced registry row kind `briefingBinding`, key = deviceId/taskId.
/// Written by the task's execution device when the editor saves.
struct BriefingBinding {
    task: TaskRef,
    target: BindingTarget,            // None (default) | Global | Space { home_device_id, space_id }
    // Denormalised schedule summary, so any device can compute expected runs
    // without reaching the execution device:
    task_name: String,
    schedule: TaskSchedule,           // Cron { expression, timezone } | Once { at }
    grace_minutes: u32,
    enabled: bool,
    deleted: bool,
    output: ScheduledTaskOutput,      // Background | Interactive
    after: Vec<TaskRef>,              // optional declared dependencies (display only, §9.4)
    always_full: bool,                // never fold into the Quiet line
    task_revision: u64,
    updated_at: i64,
}

/// Synced registry row kind `briefingFeed`, key = deviceId/taskId/editionDate/briefingKey.
/// Written by the execution device after each run settles, for the edition day the
/// run's `scheduled_for` falls in (in the *briefing's* timezone, §12).
struct BriefingFeed {
    task: TaskRef,
    briefing: BriefingScope,
    edition_date: NaiveDate,
    runs: Vec<FeedRun>,               // every run that day, oldest first; capped at 96, then counted
    latest: Option<FeedDigest>,       // digest of the newest run that published
    updated_at: i64,
}
struct FeedRun {
    run_id: String,
    scheduled_for: i64,               // epoch ms
    finished_at: Option<i64>,
    state: ScheduledRunState,         // existing enum
    detail: Option<String>,           // failure reason, ≤ 500 chars
    manual: bool,
    quiet: bool,                      // §6.4
    artifact: Option<ArtifactPin>,
}
struct ArtifactPin { artifact_id: String, revision: u32, device_id: String, run_at: i64 }
struct FeedDigest {
    artifact: ArtifactPin,
    status: ReportStatus,             // Complete | Partial | Blocked | Unknown (§6.2)
    coverage: Option<String>,         // the coverage or status line, ≤ 300 chars
    headline: String,                 // first lines, plain text, ≤ 600 chars (§6.3)
    asks: Vec<ParsedAsk>,             // ≤ 10
    links: Vec<Link>,                 // ≤ 50, {text, url, kind: Pr|Issue|Ticket|Doc|Other}
    body: Option<String>,             // sanitised markdown, ≤ 4 KB; the headline task gets ≤ 32 KB
    body_truncated: bool,
    executing_device_id: String,
}
struct ParsedAsk { text: String, detail: Option<String>, key: String /* hash(task, normalised text) */ }

/// Synced registry row kind `briefingEdition`, key = briefingKey/editionDate.
/// Space briefings: written only by the home device. Global: never synced; each
/// viewing device assembles it locally (§9.6).
struct BriefingEdition {
    briefing: BriefingScope,
    edition_date: NaiveDate,
    timezone: String,
    assembled_at: i64,
    ready: bool,                      // false until ready_by has passed or every expected run settled
    headline: Option<SectionRef>,
    sections: Vec<Section>,
    quiet: Vec<SectionRef>,           // folded into one line
    not_running: Vec<NotRunning>,     // paused or disabled bound tasks
    space_status: Option<SpaceStatusSection>, // §8.4
    asks: Vec<EditionAsk>,
    counts: EditionCounts,            // reported, failed, late, missing, partial, asks_open
}
struct Section {
    task: TaskRef,
    task_name: String,
    executing_device_id: String,
    run_at: Option<i64>,              // epoch ms of the run shown
    runs_today: u16,
    outcome: Outcome,                 // §9.2
    reason: Option<String>,           // failure, skip or dependency text
    digest: Option<FeedDigest>,       // pinned: the revision it shows never changes
    dependency_note: Option<String>,
}
enum Outcome { Published, Partial, Blocked, Failed, Late, Missing, Skipped, Paused,
               ExecutingDeviceOffline, NotDue /* one-time tasks on other days never appear */ }
struct EditionAsk {
    key: String,                      // Required Action dedupeKey, or ParsedAsk.key
    source: AskSource,                // RequiredAction { work_item_id, request_id } | Parsed { task }
    title: String, detail: Option<String>,
    actions: Vec<String>,
    state: AskState,                  // Open | Resolved { at, by } | Dismissed { at }
    card: Option<String>,             // Needs-you card id when one was raised
}
```

Notes:
- `briefingKey` is `"global"` or `"space:<spaceId>"`. Space ids are globally unique, so the home device id is carried only for display and routing.
- `BriefingEdition` is "current state only" in registry terms: one row per day, rewritten as runs land, and deleted when retention expires (§13).
- Size budget: digests ≤ 4 KB each and the headline ≤ 32 KB. An edition is capped at 64 KB; past the cap, the bodies of the oldest non-headline sections are dropped first and their headlines kept. At 30 days and two or three opted-in Spaces this is about 2–6 MB, the same order as today's registry. **This is tighter than the Lead's ≤ 32 KB per section** (see Decision D6).

## 6. Feed format and parsing

The feed is the existing `Results: <task>` artifact. There is **no new mandatory format**. The parser is lenient: anything it does not recognise is plain body text.

### 6.1 Which revision

The run's own revision: `ScheduledRun.results.{artifact_id, revision}` when set, otherwise the newest revision that passes `run_provenance`, as `briefing::read` does today. It is pinned into the feed by `(artifact_id, revision)`. A later edit never changes a past section.

**Interactive runs** have no results contract (guide: "Interactive runs get no contract and are not checked"), and Background output needs a work item in a Space **on the execution device**. P0 lists A, E and H as having no Space, but David has placed them in the MacBook Work Space (D-82). The primary path is for David to run them as **Background** tasks in the Work Space on the MacBook, so they publish `Results:` like every other source. As a secondary path, for **Interactive** tasks only, the briefing can be fed from the run's **final assistant message** (labelled "from the run's last message", with no provenance stamp). See Decision D3.

### 6.2 Optional header (first non-blank lines)

| Pattern (case-insensitive, leading `**`/`_` stripped) | Becomes |
|---|---|
| `Status: complete` / `partial` / `blocked` (optionally `— <reason>`) | `status`, and `coverage` = the rest of the line |
| A bold line that starts with `Coverage` or `Partial coverage` (F, B) | `status = Partial` if it says partial, missing or unavailable, else Complete; `coverage` = the line |
| `All clear` / `Needs a look` as the first line (I, J) | Complete / Partial; the line becomes the headline |
| `<TASK>, <YYYY-MM-DD>` title line (B) | Skipped for the headline |
| `Run: <id>` line (report-01) | Skipped |
| None of these | `status = Unknown`; shown as "reported" |

`Status: blocked` shows as **Blocked** (amber). `partial` shows as **Partial**. A run the scheduler marked `Failed` is **Failed** whatever the body says.

### 6.3 Headline

The first one to three non-blank lines after the header, stripped of markdown, ≤ 600 characters. When the body starts with a heading, the first list items under it are used instead (for example B's `## Today` → `### First, regardless` items).

### 6.4 Quiet

A run is **quiet** when all of these hold: status is Complete or Unknown, there are no asks, no open Required Action from the task, the body after the header is one line of ≤ 200 characters, and the task is not `always_full`. Examples: "no stalls found" (H), report-01's "no stalled workers…" (Q), R's "skipped, busy". A task whose runs today were all quiet folds into the single **Quiet** line (for example "Watchdog · 36 runs · nothing to report"). One non-quiet run unfolds the task.

### 6.5 Asks

- A heading matching `Needs your call`, `Needs you`, `Decisions needed` or `Questions for David` (any level). Each top-level list item under it is one `ParsedAsk`: the first sentence is the title and the rest is the detail. Parsing stops at the next heading of the same or higher level.
- Soft confirmations ("Tell me if any of these are wrong.", "Is this still real?") are **not** parsed as asks. They stay in the body. This keeps the asks list short. B's `## Still open from you` stays body text.
- Open **Required Actions** on the task's work item, matched by task identity (the same key `need_you_for` uses), are asks with `source = RequiredAction`. They take precedence: a parsed ask whose normalised title matches an open Required Action from the same task is dropped (dedupe, §11).

### 6.6 Links

Markdown links, autolinks, `<a href>` and `<mention url=…>` are all extracted, deduplicated by URL, and classified by pattern: GitHub PR or issue, Linear ticket, Notion, otherwise Other. They are shown as a count chip on the section and as a list in its expanded body. `mast-artifact:` links stay in-app links.

### 6.7 Sanitising and rendering

Bodies are markdown with inline HTML (report-02: `<b>`, `<code>`, `<br />`, `<mention url=…>`).
1. Parse with the existing markdown renderer (`docs/internal/markdown-preview.md`) in **untrusted mode**.
2. Allowlisted inline HTML: `b strong i em code br s del sub sup kbd`. `<mention url=X>text</mention>` becomes a link chip. `<a href>` becomes a link. Everything else (`script`, `style`, `iframe`, `img`, event attributes, `style=`) is dropped, and the tag's text is kept.
3. URL schemes: `https`, `http` and `mast-artifact:` only. Others render as plain text.
4. No remote fetches: no images and no link previews. Links open in the browser only on click.
5. Truncation happens on a block boundary and is marked "… open the full report".

## 7. Attachment and per-Space opt-in

### 7.1 Task editor: the "Briefing" field

A new field in the scheduled-task editor (mockup 4), under Output:

- **None** (default). The task feeds nothing and appears in the Unassigned tray.
- **Global**.
- **A Space**, grouped by device: "This device · laptop" (Mast, Personal), "MacBook" (Work), "Desktop" (…). The list comes from the synced `Space` rows (`deviceId` and display name), so a Space homed on another device is selectable while that device is asleep. A Space whose briefing is off shows "briefing off" and a **Turn on** link. Saving a binding to it does not turn the briefing on by itself; the task then waits in the tray with "Space briefing off".
- The field is **independent of the task's own Space**. The task's Space is where it runs and publishes (it must be on the execution device). The binding is where its result is *read*. This is how a task that runs on the laptop can feed "MacBook · Work".

Saving writes a `briefingBinding` row from the execution device.

### 7.2 Why the binding carries a schedule summary

Task definitions are not synced today; the Scheduled tasks page reaches them through the execution device. The Space's home device must still know what was *expected* when the execution device is asleep, so it can say "laptop offline" instead of "missing". The binding row therefore carries the schedule, grace, enabled and deleted flags. It is rewritten whenever the task is saved, paused or deleted.

### 7.3 Per-Space opt-in

Space settings → **Briefing** (mockup 4):
- **Daily briefing** on/off (default **off**).
- **Ready by** (time; default: after the latest expected run + grace).
- **Timezone** (default: the home device's).
- **Headline task** (any bound task; default none).
- **Include Space status** (when the Space has a Space Manager).
- **Include in global briefing** (default on).
- **Keep editions**: 7 / 30 (default) / 90 days / forever.
- **Needs-you cards**: Off / Required Actions only (default) / All asks.
- A list of the bound tasks with their device, schedule and state, and an **Add task…** picker that edits a binding.

The setting syncs (`briefingSettings`). Any device can change it, but only the home device acts on it.

### 7.4 Unassigned tasks tray

Settings → **Briefing** (global) lists every non-deleted task on every device whose binding is None, or whose target Space briefing is off. Each row shows the device, schedule and last run, with **Attach to…**. Tasks whose execution device is offline are listed from their last synced binding row, with a note. Tasks are **never** placed in Global implicitly (D-82).

## 8. Cross-device behaviour

### 8.1 Who writes what

| Record | Written by | Read by |
|---|---|---|
| `briefingBinding` | Execution device (on save, pause, delete) | Everyone |
| `briefingFeed` | Execution device (after each run settles; also once at "ready by" if a run is still pending) | Home device (Space), every device (Global) |
| `briefingEdition` (Space) | Home device | Everyone |
| `briefingSettings` | Any device | Everyone; acted on by the home device |
| Ask state | The device where David acts writes the edition-ask state; Required Actions resolve through the existing path | Everyone |
| Full report | Already on the execution device (artifact owner) | Through `ArtifactContent` forwarding |

The execution device writes the digest at publish time, so assembly never needs to call another device. The home device needs only synced rows.

### 8.2 Home device offline or asleep

- Other devices show the **last synced edition**, with a banner: "MacBook last seen 22:41 yesterday · today's edition hasn't been put together yet · showing Wed 2 Dec".
- Today's entry in the day picker is "not yet assembled", never "missing runs".
- Asks from the shown edition stay actionable when they are Required Actions (those sync). Parsed asks are read-only until the home device is back.
- **Open full report** says "on MacBook (offline)" and is disabled. This is the existing `contentAvailable=false` path.

### 8.3 Execution device offline

When a bound task's execution device has not been seen since before a run was due, the section reads **"laptop offline since 03:10"**, not Missing. The edition is still assembled from what did arrive.

### 8.4 Space status section (optional source)

When the Space has an enabled Space Manager (`space-manager-v1`) and **Include Space status** is on, the edition adds a **Space status** section from the Space Manager's `space-status` artifact (typed JSON on the Space root). Only revisions published by a chat in the Space Manager role's chain count. It shows the summary, the asks that are still open Required Actions and one compact line per project. An ask matches by `dedupe_key` only a request raised by a chat in the Space Manager's chain; when the ask names a `project`, a request inside a different project never matches, and the oldest match is linked. With no trusted revision the summary reads "Space Manager on; no Space status yet". When the newest trusted revision fails to read or validate, it reads "Space Manager on; its latest Space status can't be read" and keeps the pin. (0.3.14 built this section from the per-project Managers' `manager-status` records; 0.3.15 switched it to the Space Manager.) It is drawn with the same row components as the other sections; the project rows have status badges, not tone edges.

### 8.5 Provisional view (deferred)

Because feeds are synced, a viewing device *could* assemble a provisional Space edition while the home device sleeps. This is deferred: the Lead's rule (only the home device assembles a Space edition) is simpler and avoids two truths. See D7.

## 9. Editions: expected runs and states

### 9.1 Expected runs for an edition day

For each binding with `enabled && !deleted`: expand `schedule` into occurrences in `[day 00:00, day 24:00)` of the **briefing's** timezone. Cron uses the task's own timezone for evaluation. `Once` produces at most one occurrence, and only on its day. The same DST rules as the scheduler apply (a nonexistent time is skipped; a repeated time runs once).

### 9.2 State table

| Outcome | Rule | Shown as | Counts as |
|---|---|---|---|
| **Published** | Run `Completed` with a stamped revision; status Complete or Unknown | green check, headline | reported |
| **Partial** | Published, header says partial or coverage gaps | amber half-circle, coverage line first | reported, partial |
| **Blocked** | Published, `Status: blocked` | amber, reason | reported, partial |
| **Failed** | Run `Failed` or `Interrupted` (including "published nothing") | red ×, `detail`, **Open run** / **Run now** (on the execution device) | failed |
| **Late** | No settled run yet, now < occurrence + grace, or a run is still active | clock, "due 05:15 · within grace until 05:45" | — |
| **Missing** | now ≥ occurrence + grace, no run recorded, execution device seen after the occurrence | red dashed ring, "no run at 05:15 (grace 30 min)" | missing |
| **Skipped** | Run `Skipped` (overlap, or grace expired in queue) | grey, scheduler reason | — |
| **Paused** | Binding `enabled == false` | footer "Not running" | — |
| **Execution device offline** | Device not seen since before the occurrence | grey, "laptop offline since …" | — (not missing) |
| **Home device offline** | (edition-level) | banner + last synced edition | — |
| **Not opted in** | Space briefing off | empty state with **Turn on** | — |

Deleted tasks are dropped from new editions; past editions keep their sections. One-time tasks appear only on their day and are never Missing on later days. Runs started with **Run now** (`manual`) count for the day they ran and never make a scheduled occurrence Missing.

### 9.3 Ready-by and assembly

- An edition is **ready** at `ready_by`, or earlier when every expected run up to then has settled. The default `ready_by` is the latest expected occurrence before noon plus its grace. For the work Space that is B's 05:45 + grace; the Lead can tune the "before noon" cut-off.
- Before it is ready, the page shows **Assembling · 6 of 9 in**, with Late rows. After ready_by, every unsettled occurrence becomes Missing.
- Recurring daytime tasks (H every 30 minutes, 09:00–17:30) keep updating the edition all day. The section shows "16 of 18 runs so far".

### 9.4 Dependencies

The scheduler does not enforce dependencies. The binding can declare `after: [TaskRef]` (display only). When a task runs before a declared upstream task has settled, or its upstream failed or went missing, its section adds "ran before GitHub briefing finished (05:18)" or "upstream failed". This covers P0's D-after-C race and B-after-all. Recommendation: let David declare dependencies in the editor ("Runs after…"), defaulting to none.

### 9.5 Multiple runs a day

The section shows the newest published run. Runs that are not quiet are listed in its expanded body, oldest first. Failures are always listed.

### 9.6 Global roll-up

Each viewing device assembles Global locally from:
- each synced Space edition for the same date where the Space is opted in **and** `include_in_global`. Each gives one row: the Space name and device, its headline line (the headline section's headline, else "N of M reported"), its asks, and failed, missing and late counts. The row links to the Space briefing.
- Global-bound tasks' feed rows, drawn as ordinary sections.

The global greeting counts open asks across all of these, deduped by key. A Space whose home device is offline shows its last edition's line, marked as such.

## 10. Read surfaces

- **Overview rail**: a **Briefing** row at the top of Overview (above the outline, with the Scheduled section), with an open-asks badge. It opens the Global briefing. When nothing is bound anywhere, the row is hidden.
- **Per Space**: each opted-in Space gets a **Briefing** row as the first child of its group in the rail, with an asks badge, and a **Briefing** entry in Space Details. Per the overhaul colour rule it is a plain row: no role colour and no stripe.
- **Briefing page** (main column, no right pane):
  1. Kicker: "Daily briefing · Thursday 3 December · ET" (the zone abbreviation is shown only when it differs from the viewer's).
  2. Greeting: "Good morning, David. **4 things** need you." (from space-status).
  3. Summary line: "8 of 10 tasks reported. 1 failed, 1 late. Assembled 05:52 on MacBook."
  4. Numbered **ask cards** (from space-status). The source chip shows the task and Space, and the state shows whether it is a Needs-you card or a soft ask.
  5. **Headline section** (open), rendered markdown.
  6. **Sections**, closed by default, one row each: status badge, task name, executing-device chip (only when it differs from the home device), run time, headline, and chips for coverage, asks and links.
  7. **Quiet** line.
  8. **Not running** footer.
  9. Day picker in the top bar: ‹ Thu 3 Dec ›, plus a menu of earlier editions within retention, each with a small outcome dot.
- **No coloured side rails**: space-status's per-project tone edges (`ProjectTone::edge`) are replaced by a leading **status badge** (an icon on a washed square). This applies to the space-status section too.
- **Layouts**: Minimal uses dots in place of status words and icon-only buttons. Compact uses smaller type, keeps the ask cards on one line each, hides headlines on closed sections and adds the status bar. Guided shows status words, provenance lines and a help card.

## 11. Asks and Needs-you

- **Required Actions** from bound tasks are already Needs-you items. The briefing lists them and adds nothing. Resolving one in the briefing uses the existing resolve path, so its card resolves too.
- **Parsed asks** become Needs-you cards only when `needs_you_cards = AllAsks`. The default (`RequiredActionsOnly`) shows them as soft asks with **Make a card**. Reason: the results contract already tells runs to raise Required Actions for anything that needs David, so auto-carding the body would double up (report-02 repeats its Required Actions in "Needs your call").
- Dedupe keys: a Required Action by its `dedupeKey`; a parsed ask by `hash(task identity, normalised title)`. A parsed ask matching an open Required Action's normalised title from the same task is dropped. Across editions, an ask with the same key carries its resolved or dismissed state forward, so yesterday's dismissed ask does not come back unless the text changes.
- Asks from a Space's **Space status** section dedupe against Required Actions by `dedupe_key`, as `SpaceStatusAsk` already does.

## 12. Timezones

- Each briefing has a timezone. Space: setting, default the home device's tz. Global: setting, default the viewing device's tz. The timezone defines the edition day, `ready_by`, and every time shown.
- A run belongs to the edition day of its **scheduled occurrence** (`scheduled_for`), not its publish time, so a 23:50 run that publishes at 00:10 stays on its day. Manual runs use `created_at`.
- Times are shown in the briefing's tz. When it differs from the viewer's, each time gets the abbreviation ("05:45 ET") and the kicker shows both ("ET · you're in PT").
- The `briefing_read` and `runAtLocal` conventions are unchanged.

## 13. Retention and history

- Editions are kept 30 days by default (7 / 30 / 90 / forever), per briefing. Global uses the global setting.
- An edition pins `(artifact_id, revision)` per section. Opening an old section reads that revision through `ArtifactContent`. Results revisions with a run stamp are already kept past revision and size limits ("That revision is kept past the artifact's revision-count and size limits"). P2 must confirm this holds for *older* stamped revisions too, not only the newest (open technical question T1).
- When a run chat is purged by "Delete archived runs", the section keeps its digest and loses **Open run**.
- Ask state lives in the edition row and expires with it.

## 14. Sync and privacy

- New registry rows carry report **digests** (≤ 4 KB, headline ≤ 32 KB) through the sync server, as transcripts already do. Today artifact *content* does not go through the registry, so this is a small widening. The feed-row writer applies the sanitiser before writing.
- Nothing is written to Notion or any external service. No remote fetches at render time.
- Peer devices that lack the capability (`briefing-v1`) are listed in the Briefing field but marked "needs update", like other capability-gated controls.
- Bindings never change where a task runs or what it can access.

## 15. The 17 P0 tasks: where each would appear

Assumes David's attachments per D-82 plus the recommendations in §17. "Work" = the MacBook work Space briefing; "Mast" = the Mast Space briefing on this machine.

| # | Task | Briefing | How it appears |
|---|---|---|---|
| A | Linear project briefing | Work (D-82) | Section, once run as Background in the Work Space on MacBook (D3); Partial when a source is missing. |
| A′ | One-time re-run of A | Work | Only on its own day (17 Sep, past), so in no current edition. Deleted. |
| B | PA daily summary | Work (recommended) | **Headline section**, open; its "Needs your call" items become soft asks. Declared after A, C, D, E, F, G, M. |
| C | GitHub briefing | Work (recommended) | Section with a `Status:` header and dense PR links. |
| D | Codespaces dispatcher | Work (recommended) | Section; **Failed** today with reason; dependency note "ran before GitHub briefing finished". |
| E | Waiting-sessions briefing | Work (D-82) | Section, once run as Background in the Work Space on MacBook (D3); always Partial (its session source is unavailable in scheduled runs). |
| F | Slack briefing | Work (recommended) | Section; the bold Coverage line becomes coverage. |
| G | Linear ticket queue | Work (recommended) | Section. |
| H | Codespace watcher (every 30 min) | Work (D-82) | Runs as Background in the Work Space on MacBook (D3). Usually folded into **Quiet** ("16 runs · no stalls found"); unfolds on a stall. |
| I | Flag health check day 0 (one-time) | None (D-82: no default) | Not shown unless David attaches it; past and deleted. |
| J | Flag health check +24h | None | As I. |
| K | One-time Codespaces dispatch | None | As I. |
| M | Personal calendar sync | Work (recommended) | Section, usually quiet aggregates; also embedded in B. |
| N | Scheduler smoke test | None (recommended) | Not shown. |
| P | Build-queue nudger | Mast (recommended) | Quiet line; unfolds when an outcome changes. |
| Q | Overnight watchdog | Mast (recommended) | Quiet line (report-01 style); unfolds on a stall. |
| R | Desktop build cleanup | Mast (recommended) | Section; **Failed** today: "work item archived or deleted", with **Fix in editor**. |

Disabled tasks (most of the fixture) that are attached appear in **Not running**. The legacy Claude registry entries and deleted Mast records are ignored (P0 Q8).

## 16. Implementation breakdown (P2–P4)

Each item is a separate reviewable branch, and every branch carries the quota-reservation fix (D-44). Review tiers follow the usual rule: proto and sync items are reviewed by Opus medium; UI items by Sonnet high.

**P2 — engine and proto (single device first)**
1. Proto: `BriefingSettings`, `BriefingBinding`, `BriefingFeed`, `BriefingEdition`, the enums and the registry kinds; capability `briefing-v1`; lenient decode tests.
2. Feed parser (pure): header, headline, quiet, asks, links and sanitiser, with fixture tests built from P0's report-01 and report-02 shapes and the conventions in §6.2.
3. Expected-run expansion for an edition day (cron and once, timezones, DST, grace) and the outcome state machine (§9.2), as pure functions with a table of tests that includes the P0 edge cases.
4. Execution-device writer: on run settle, write or update `briefingFeed`; on task save, pause or delete, write `briefingBinding`. Pinned revisions; last-message fallback for Interactive tasks only (D3, secondary).
5. Home-device assembler: build or update `briefingEdition` from synced feeds and bindings, ready-by, dedupe of asks against Required Actions, quiet folding, size caps.
6. `briefing_read {kind: "edition", briefing?, date?}` so agents (including B) can read an edition. Optional; it reuses `BriefingQuery`.
7. Retention sweep and the pinned-revision keep rule (T1).

**P3 — UI**
1. Shared components lifted from `space_briefing.rs`: kicker, greeting, ask card, plus a new section row with status badge (no tone edges).
2. Briefing page: day picker, headline, sections, quiet, Not running, banners for each §9.2 state, in the three layouts.
3. Overview rail rows (Global, per Space) with badges; the Space Details entry.
4. Task editor **Briefing** field with Spaces grouped by device, and "Runs after…" (if D5).
5. Space settings → Briefing; global Settings → Briefing with the Unassigned tray.
6. Screenshots for David (D-54) before merge.

**P4 — cross-device, global and Needs-you**
1. Cross-device bindings to Spaces on peer devices; offline banners (home or execution device); `contentAvailable=false` open-report path.
2. Global roll-up assembled per viewing device.
3. Needs-you integration: **Make a card**, `AllAsks` mode, ask state carried across editions.
4. Multi-device test matrix (laptop and MacBook-like peer, one asleep): sync, ready-by, missing vs offline.

## 17. Decisions for David

Each has a recommendation; the Lead's direction is kept unless noted.

1. **D1: Where do B, C, D, F, G and M go, and which device runs them?** (P0 Q1/Q2) The fixture profile's device is unknown. *Recommendation:* David attaches each task himself; the default stays **None**, so nothing appears until he does. Suggested attachment: all six to **MacBook · Work**, P/Q/R to **Mast**, and I/J/K/N left as None.
2. **D2: Is B the Work briefing's headline?** (P0 Q4) *Recommendation:* yes. B is the headline task; the domain feeds are sections below it; the global briefing shows only B's first line and the asks.
3. **D3: How A, E and H feed the Work briefing.** David has already placed them in the MacBook Work Space (D-82); today they have no Space, so they publish no `Results:` artifact. *Recommendation:* David runs A, E and H as **Background** tasks in the Work Space on the MacBook, with a work item there. They then publish `Results:` like the other sources. *Secondary:* for tasks that must stay **Interactive**, feed the briefing from the run's last message, labelled as such and without a provenance stamp. The editor suggests Background when an Interactive task is attached.
4. **D4: Parsed "Needs your call" asks.** *Recommendation:* show them in the briefing, but raise Needs-you cards only for Required Actions by default, with **Make a card** per ask. This avoids duplicates, since runs already raise Required Actions. (The Lead suggested asks *can* become cards; this keeps that as opt-in.)
5. **D5: Declared dependencies ("Runs after…").** *Recommendation:* add them as display-only metadata to explain misses such as D's. Do not make the scheduler enforce them in this project.
6. **D6: Inline size.** *Recommendation:* 4 KB per section digest and 32 KB for the headline, 64 KB per edition, rather than 32 KB per section, so 30–90 days of history stays small in the registry. The full report is always one click away through the owning device.
7. **D7: Provisional edition while the home device sleeps.** *Recommendation:* not now. Show the last synced edition plus "not yet assembled" (Lead's rule). Revisit after P4 if the MacBook is often asleep in the morning.
8. **D8: Global default.** *Recommendation:* Global is on once at least one binding exists; each Space is off until David turns it on (D-79).
9. **D9: Ready-by default.** *Recommendation:* the latest expected run before noon plus its grace (05:45 + grace for Work); David can set a fixed time per briefing.
10. **D10: Quiet rule.** *Recommendation:* the heuristic in §6.4, plus a per-task "Always show in full" switch; no new header field.
11. **D11: One-time tasks and the smoke test.** (P0 Q3) *Recommendation:* one-time tasks show only on their own day if attached; N stays unattached.

Open technical questions for P2 (no decision needed from David):
- **T1**: Are older stamped `Results:` revisions kept, or only the newest? Pinned history needs the former; otherwise past sections fall back to their digest.
- **T2**: Where should the edition-ask state live if a Space briefing is turned off and on again? Proposal: in the edition rows, so turning it off keeps history until retention.
- **T3**: Does registry presence give a reliable "last seen" for a sleeping MacBook (`Device.last_seen_at`), or do we need the presence frame time?

## 18. Mockups

`docs/design/daily-briefing/`:
- `index.html` — index of the pages below.
- `01-global/` — Overview rail entry and the Global briefing: per-Space headlines, asks, a failed task, an offline MacBook Space.
- `02-work-space/` — MacBook Work briefing viewed from the laptop: PA headline, collapsible sections (Linear, GitHub, Slack, Codespaces failed, waiting sessions, watcher folded into Quiet), Not running footer, day picker.
- `03-mast-space/` — Mast briefing with the Space status section and ops tasks (watchdog quiet, build cleanup failed).
- `04-settings/` — Space Briefing opt-in, the task editor Briefing field with peer-device Spaces, and the Unassigned tray.
- `05-states/` — late, missing, failed, partial, paused, execution device offline, home device offline, not opted in.

Every page has Minimal, Compact and Guided (keys 1–3) and light and dark (key d). All data is placeholder.
