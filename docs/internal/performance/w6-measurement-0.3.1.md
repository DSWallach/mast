# Mast v0.3.1 · W6 Read-Discipline Measurement (`321b6ff71`)

Measurement record for **W6** (Tier-1 scaffold landed `321b6ff71` + Work Outline project instruction proposal `20222936ef6c9ffd6d95c07d726c4293` approved by David on `Mast V0.3..1 Development`).

- **Plan §4 targets:** `Read` bytes per task down `≥ 25%`; unbounded whole-file `Read` calls over 300 lines per task down `≥ 50%`.
- **Plan §5 evidence class:** Process and text (`20 landed tasks, verdict recorded but never blocks a release`; `"insufficient evidence"` below `10` landed tasks).
- **Instrument:** `scripts/analytics/token-efficiency-report.py` (`--claude-dir`, `--claude-project-filter=-Work-mast`, `--since-ms` / `--until-ms`, `claude_transcript_tools.read_metrics`).

## 1. Baseline vs Interim Post-W6 Window (Cutoff: `2026-12-01 19:34 EST` / `1796171640000` ms)

| Host & Window | Sessions (`n`) | `Read` Calls (Bounded / Unbounded) | `Read` Bytes / Session | Unbounded `>300`-Line Reads | `>300`-Line Reads / Session | Repeated Reads | Status |
|---|---:|---|---:|---:|---:|---:|---|
| Laptop pre-W6 (`< 19:34 EST`) | 348 | 610 (402 / 208) | 52,565.0 B | 33 (970,112 B) | 0.095 | 169 | `measured` (baseline) |
| Desktop pre-W6 (`< 19:34 EST`) | 71 | 180 (62 / 118) | 135,352.9 B | 28 (1,027,669 B) | 0.394 | 42 | `measured` (baseline) |
| Laptop post-W6 (`≥ 19:34 EST`, re-run 2026-12-02) | 19 | 10 (8 / 2) | 7,495.3 B | 0 (0 B) | 0.000 | 7399 | `insufficient evidence` (sessions, not landed tasks; scaffold not live) |
| Desktop post-W6 (`≥ 19:34 EST`) | 0 | 0 (0 / 0) | 0.0 B | 0 (0 B) | 0.000 | 0 | `insufficient evidence` (`n < 10`) |

**Cutoff behavior.** A transcript is assigned whole to one window by its earliest event timestamp (file mtime when none). `--since-ms` keeps sessions that started at or after the cutoff and `--until-ms` keeps those that started before it. A session that straddles the cutoff counts entirely in the pre-cutoff window, so the post window holds only sessions that began after the landing. Both bounds apply to `--bundle`, CSV and SQLite enrichment inputs per event instead.

**Raw outputs.** The JSON the table was read from is committed in `docs/internal/performance/w6-raw/` (`{laptop,desktop}-{pre,post}.json`, `--format json`, same cutoff). The laptop post file is the 2026-12-02 re-run; the other three match the table.

## 2. Verdict (Plan §5)

- **Current verdict:** **`insufficient evidence`** (`n = 19` post-W6 Claude sessions on laptop at the 2026-12-02 re-run (6 at the first run), `0` on desktop. Sessions are not landed tasks, and the 10-task minimum counts landed tasks; additionally, `TIER1_SCAFFOLD` from `321b6ff71` is not yet live in the running engine until David restarts on the rebuilt v0.3.1 binary, so only Work Outline instruction `20222936` was active during this window).
- **Release impact:** Per Plan §5, W6 is in the **Process and text** evidence class — its verdict is recorded here and **does not block v0.3.1 release**. Keep the instruction and Tier-1 scaffold active and re-evaluate once `≥ 20` post-rebuild tasks land.

## 3. Re-Run Commands (20-Task Post-Rebuild Checkpoint)

```sh
# Laptop post-W6 window (replace cutoff ms with post-rebuild timestamp if isolating TIER1_SCAFFOLD)
python3 -I scripts/analytics/token-efficiency-report.py \
  --claude-dir ~/.claude/projects \
  --claude-project-filter=-Work-mast \
  --since-ms 1796171640000 \
  --format markdown

# Desktop post-W6 window (read-only over ssh)
ssh desktop 'python3 -I - --claude-dir ~/.claude/projects --claude-project-filter=-Work-mast --since-ms 1796171640000 --format markdown' \
  < scripts/analytics/token-efficiency-report.py
```
