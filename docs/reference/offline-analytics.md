# Offline analytics bundle, schema v1

The CLI exports a snapshot of one instance with
`mast analytics export --output <dir>`.
Use `--profile-dir <dir>` to select an existing local profile snapshot. Mast
takes the installation identity from the configured data directory and
requires the snapshot to belong to the same installation. W5-T11 will
supply ledger outcomes to the export and connect
`mast stats --bundle <dir> [--bundle <dir> ...]` to the comparison report.
Today the CLI leaves outcomes empty and records
`outcome_projection_unavailable`. A missing billing database records
`missing_usage`.
A comparison describes observed work. The controlled v0.3.0 release benchmark has
its own inputs and results.

Choose a fresh destination directory on a private local filesystem. The writer
reserves the directory, writes the data files, then writes `SHA256SUMS`. Readers
require all checksums and verify the CSV against the JSON. Export reads the
local persisted registry and billing SQLite database with read-only connections.
Each database read uses its own consistent SQLite transaction. For a shared
point-in-time cutoff, provide snapshots captured together while writes were
quiesced. The report opens bundle files only.

| File | Contents |
| --- | --- |
| `manifest.json` | Schema version, instance identity, export timestamp in Unix milliseconds, exporter build and revision, source kind, and row counts |
| `snapshot.json` | Work items, chats, retained usage measurements, outcomes, and source gaps |
| `turns.csv` | The same retained measurements in CSV, with one row per retained measurement rather than one per turn |
| `SHA256SUMS` | SHA-256 digests for the three data files, in the file order above |

Item, chat, turn and observation IDs are local to the instance. Task evidence
records a W-task code, branch, and full landing commit SHA when available.
The local CLI export currently writes `landing_sha: null` for every work
item. The turn's recorded
item ID takes precedence over its chat's current assignment. Chat model and
context window describe the stored chat configuration or latest observed model.
Turn build and revision come from the historical measurement context. They
can differ from the exporter build. An empty field or `null` means the source
has no usable value. A recorded zero remains zero.

The exporter uses the billing query's FILTER for overlapping measurements.
Cache reads and writes are included in input. The schema represents ledger
cost in integer USD millionths and quota as provider and unit pairs. The
export projects only the fields
in this format and redacts recognized credential-like strings and path-like
titles. It never copies raw context, arbitrary settings fields, credential
paths, provider credentials, peer tokens, transcripts or journals. The resulting
files still contain private work metadata.

The comparison accepts multiple exports from the same instance, including a
frozen baseline and a later export. For each instance-local turn or observation
ID it uses the newest copy by export timestamp, breaking ties by bundle path.
It retains all measurements of the selected turn.

The comparison requires the same W-task code, branch and full landing SHA to
combine work across instances. For current local CLI exports, tracker tasks
stay instance-local. A task with a W-task code but an incomplete key records
`missing_task_key`, and usage without a matching local item records
`missing_work_item`. B2 and B3 are met for synthetic snapshots only, pending
the W5-T11 projection and stats dispatch.
Conflicting evidence is reported. Two valid observations of the same task,
version and role contribute one task sample. Token measurements sum across
hosts for that sample. Outcome metric values are task-role totals, so repeated
equal values contribute once and conflicting values are omitted with a gap.

The comparison groups completed tasks by recorded Mast version and W4-T5
role, domain and complexity. An accepted or landed outcome can establish
completion for a version. A completed tracker item with one observed version
can contribute usage and will show missing outcomes as gaps. Each metric lists
its available task samples and their median. Missing values are excluded from
the metric distribution and do not change the cohort's completed-task count.

## Ledger projection

The exporter takes an optional list of typed outcome observations. An absent
projection records a bundle-level gap. An empty projection records that the
ledger was readable and had no observations.

| Field | Meaning and unit |
| --- | --- |
| `observation_id`, `item_id` | Stable instance-local observation ID and optional local item ID |
| `evidence` | Optional W-task code, branch and full landing commit SHA |
| `class`, `role` | Optional W4-T5 task class with provenance, and the role for the observation |
| `build.version`, `build.revision` | Mast version and build revision for the observation. The build revision and landing commit identify different things. |
| `source` | Ledger or release history |
| `accepted`, `landed` | Optional independent booleans |
| `review_rounds`, `reopens`, `repair_rounds`, `stronger_model_escalations` | Optional whole counts for this task, role and version |
| `integrated_green_ms` | Optional elapsed milliseconds to integrated green |
| `quota` | Optional list of provider, unit and whole amount, with one entry per provider and unit |
| `cost_usd_micros` | Optional whole millionths of USD from cached pricing |

`compare_bundles(&[PathBuf]) -> Result<ComparisonReport>` returns serializable
cohorts with their completed-task counts, sorted samples and medians, plus
structured evidence gaps. Boolean samples are zero or one. The number of
samples for a metric may be smaller than the cohort's completed-task count.
