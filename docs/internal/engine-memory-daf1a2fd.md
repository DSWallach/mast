# Engine memory findings (bug daf1a2fd)

2026-12-03. The laptop engine (v0.3.7, GUI process, 267 threads) had 2.3 GiB RSS,
2.2 GiB of it anonymous heap. Its profile holds 524 MB of journals, a 211 MB
`docs.sqlite3` with a 550 MB WAL, and a 287 MB `token-usage.sqlite3`.

## Method

A read-only copy of the laptop profile (SQLite `.backup` of each database, plus
journals, artifacts and tool blobs) ran on the desktop under `mast headless`
(v0.3.7 binary, `installed` profile) in a sandbox HOME, with its own IPC port
and no session, peer link or agent binaries. RSS was sampled every 15 s for
5 minutes. Allocation sites came from a run with jemalloc preloaded
(`prof:true`, 128 KiB sampling, a dump every 512 MiB allocated), symbolised
with `addr2line`.

## Findings

| | v0.3.7, glibc default | v0.3.7, 2 arenas | v0.3.7, jemalloc | this fix |
|---|---|---|---|---|
| Peak RSS | 912 MB (75 s) | 375 MB | — | 348 MB (60 s) |
| RSS at 5 min | 517 MB, rising | 259 MB | 250 MB | 166 MB |
| RSS at 10 min | — | — | — | 147 MB, flat since ~4 min |

- The engine allocates about 19 GiB in its first 4 minutes (~80 MB/s). With
  glibc's per-thread arenas, that churn is left behind as free-but-resident
  memory. The live heap is only 120 to 275 MB.
- Largest live sites at 4 minutes (jemalloc, est. live bytes):
  - 132 MiB, `OrchestratorWakes::ctx` → `DocHost::open`: the wake evaluator
    opened (and cached) a full session doc for every coordinator it evaluated,
    to check whether its queue was empty. It grew from ~4 MiB to 132 MiB as
    evaluations went through the backlog.
  - 83 MiB, `RegistryDoc::from_bytes`: the registry rows, deserialized from
    JSON (`fields: BTreeMap<String, Value>`). This is the steady registry
    footprint.
  - 11 MiB, tokio tasks of `DocHost` workers for those open docs.
  - 9 MiB, `SessionDoc::command_outcomes` via `rejected_sends` on open.
- Largest churn: `RegistryDoc::overlay_rows` clones every row of a kind on each
  read (`work_outline_inputs` alone clones 7 kinds); 47 MiB of clones were live
  at one sample.
- The doc LRU (12 warm docs, 80 MB budget) runs only inside `open` and skips
  docs touched in the last 30 s, so a burst of opens stayed resident.

## Fix (work/bug-engine-memory)

1. `ctx` peeks at the queue from the snapshot (`DocHost::peek_queue_nonempty`)
   and opens the doc only when the queue holds something.
2. A 30 s idle sweep runs the doc LRU.
3. Linux/glibc: `M_ARENA_MAX` 2 (unless `MALLOC_ARENA_MAX` is set) and
   `malloc_trim(0)` once a minute in engine modes.

## Not fixed here (follow-ups)

- `overlay_rows` clone churn: return borrowed rows when no pending op touches
  them.
- Registry rows as `serde_json::Value` maps (83 MiB for this profile).
