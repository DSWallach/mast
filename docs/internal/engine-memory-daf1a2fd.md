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

| | v0.3.7, glibc default | v0.3.7, 2 arenas | v0.3.7, jemalloc | first fix (042ac97e7) | after review (08265f57f) |
|---|---|---|---|---|---|
| Peak RSS | 912 MB (75 s) | 375 MB | — | 348 MB (60 s) | 340 MB (15 s) |
| RSS at 5 min | 517 MB, rising | 259 MB | 250 MB | 166 MB | 119 MB |
| RSS at 10 min | — | — | — | 147 MB, flat since ~4 min | 163 MB; 119 to 185 MB from 4 min on, no trend |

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

1. `ctx` reads the queue from the open handle or a cached bit
   (`DocHost::cached_queue_nonempty`), decoding the snapshot only when it
   changed, and opens the doc only when the queue holds something.
2. A 30 s idle sweep runs the doc LRU.
3. Linux/glibc: `M_ARENA_MAX` 2 (unless `MALLOC_ARENA_MAX` is set) and
   `malloc_trim(0)` once a minute in engine modes.

## Review follow-up (08265f57f)

### Queue check cost

The first fix decoded a closed coordinator's whole snapshot on every wake
evaluation (under the wakes lock) and on every `GetWakeStatus` (on the async
executor). The review fix caches one bit per closed doc, keyed by the snapshot
row's stamp (`saved_at`, blob length, cursor, epoch; read without the blob).
It decodes only when the stamp changes, before the wakes lock is taken and on
the blocking pool. An LRU eviction records the bit as it saves, so an evicted
doc needs no decode at all.

Per-chat cost on the profile copy (1037 chat docs, 211 MB `docs.sqlite3`,
`queue_check_cost_on_a_profile_copy`, opt-level 3):

| Check | Total | p50 | p99 | Max |
|---|---|---|---|---|
| Decode every check (042ac97e7) | 165 s | 35 ms | 1.56 s | 8.4 s |
| First check after a snapshot change (decode, cache) | 117 s | 8.4 ms | 1.38 s | 9.6 s |
| Later checks, cached bit | 0.23 s | 28 µs | 5.3 ms | 26 ms |

v0.3.7 paid the decode once per coordinator on `open` and then kept the doc
resident, which is the memory this bug is about. The cached bit keeps the
once-per-doc decode and drops the resident doc. A checked doc that is open (or
being evicted) is read from its handle, as before.

### Arena count

The headless engine (08265f57f) ran on the profile copy for 5 minutes per run,
restored before each run. A websocket client called `EngineInfo` and
`GetWakeStatus` (40 chats, round-robin) every 100 ms. CPU is the engine's
utime+stime. The desktop was shared with other build slots (load average 5 to
30 on 24 cores), so the latency tails are mostly noise. Two runs per setting
(192 is glibc's default for 24 cores; order 192, 2, 2, 192, then 4, 4):

| `MALLOC_ARENA_MAX` | Peak RSS | RSS at 5 min | CPU, first 60 s | CPU, 5 min | `EngineInfo` p50 / p99 | `GetWakeStatus` p50 / p99 |
|---|---|---|---|---|---|---|
| 192 (default) | 1049, 1015 MB | 379, 190 MB | 15, 13 s | 21, 15 s | 0.36, 0.30 / 6.0, 2.1 ms | 0.61, 0.50 / 278, 25 ms |
| 4 | 477, 568 MB | 246, 315 MB | 17, 15 s | 20, 17 s | 0.39, 0.35 / 9.2, 2.5 ms | 0.67, 0.55 / 287, 41 ms |
| 2 (shipped) | 340, 384 MB | 119, 259 MB | 18, 19 s | 20, 21 s | 0.37, 0.33 / 4.1, 6.6 ms | 0.55, 0.49 / 94, 35 ms |

Two arenas cost about 4 CPU-seconds more in the startup burst (about 30% of
it) and nothing measurable after the first minute. RPC latency shows no
difference above the run-to-run noise. Peak RSS falls by about two thirds. We
keep 2; `MALLOC_ARENA_MAX`, or `glibc.malloc.arena_max` in `GLIBC_TUNABLES`,
overrides it.

## Not fixed here (follow-ups)

- `overlay_rows` clone churn: return borrowed rows when no pending op touches
  them.
- Registry rows as `serde_json::Value` maps (83 MiB for this profile).
