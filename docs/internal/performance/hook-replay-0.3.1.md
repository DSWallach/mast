# Mast v0.3.1 offline hook replay

**W4 decision.** Keep the hook pack off. None of the simulated rules cleared its individual gate in the pooled child-worker sample. All exact candidates together would have saved **1.893%** of carried tool bytes before applying the survival gates. The qualifying pack saves **0%**, against the **10%** requirement. R4 lacks historical file-stat evidence. The R5 result applies to the window specified below and informs W5.

## Results

The reduction denominator is all paired tool output carried in the worker cohort, including output the rules leave intact. A carried byte-request is one UTF-8 result byte carried into one later recorded request in the same uncompacted segment. Raw savings count each dropped byte once. The study applies the ≥3% carried reduction gate and the per-rule survival gate jointly.

| Rule | Results changed | Raw bytes saved | Carried byte-requests saved | Carried reduction | Anchors surviving | Survival gate | Verdict |
|---|---:|---:|---:|---:|---:|---:|---|
| R1 · first 200 Read lines | 32 | 900,680 | 21,680,443 | 0.620% | 85/129 (65.89%) | 99.5% | Both gates fail |
| R2 · Git stat and 4 kB prefix | 5 | 61,245 | 1,397,073 | 0.040% | 25/34 (73.53%) | 98% | Both gates fail |
| R3 · shell reader head and tail | 21 | 143,150 | 6,884,540 | 0.197% | 18/24 (75.00%) | 98% | Both gates fail |
| R4 · stat-verified unchanged Read | 0 | 0 | 0 | 0% observed | Unmeasurable | 99.5% | Insufficient evidence |
| R4 · identical full-content proxy | 1 | 9,882 | 19,764 | 0.0006% | No anchors observed | 99.5% | Insufficient evidence |
| R5 · Mast chat response windows | 22 | 351,103 | 36,185,340 | 1.035% | 52/79 (65.82%) | 98% | Both gates fail |

R5 changed 22 `wait_for_turn` results and no `read_chat` results in the worker cohort. R1 saved 8.45% of desktop worker carried bytes in the 12 linked transcripts there, with 28 of 36 anchors surviving. Both host samples independently failed the R1 survival gate.

### Lost anchors by class

Each cell counts distinct class/value pairs per changed result that were present before replay, referenced by the next assistant response or its tool arguments, and absent from the retained text and summary. A value can qualify under two classes, such as a backticked symbol. Every changed worker result had a later assistant response eligible for scoring.

| Rule | Paths | Symbols | Line numbers | Error codes | Quoted strings | Commit IDs |
|---|---:|---:|---:|---:|---:|---:|
| R1 | 4 | 31 | 1 | 0 | 8 | 0 |
| R2 | 1 | 7 | 0 | 0 | 1 | 0 |
| R3 | 2 | 3 | 0 | 0 | 1 | 0 |
| R5 | 10 | 4 | 5 | 1 | 4 | 3 |

R1 and R2 can discard identifiers and references outside the retained prefix. R3 can drop matches from the middle of the result. R5 can lose all six measured classes when dropping old replies or clipping a reply. Exact R4 had no qualifying result, and the single changed proxy result had no detectable anchor to score.

## Corpus and replay

Replay used Claude Code JSONL files in the same `Work-mast` project-directory filter as M0 (baseline at `36e044a1`). The script joins M0 bundle Claude Code child chat IDs to native session IDs in local Mast journals. It excludes explicitly non-worker roles and includes child chats with missing role metadata as a worker proxy. The join supplies parentage, while `requiredReport` and complete role attribution were unavailable from these inputs. The gate applies to the linked proxy sample. The other sessions include unmapped sessions and provide a coverage comparison.

| Host and cohort | Transcripts | Paired results | Raw bytes | Carried byte-requests |
|---|---:|---:|---:|---:|
| Laptop · linked child worker proxy | 284 | 14,610 | 52,119,877 | 3,421,302,316 |
| Desktop · linked child worker proxy | 12 | 593 | 3,088,828 | 73,790,399 |
| Pooled child worker proxy | 296 | 15,203 | 55,208,705 | 3,495,092,715 |
| Laptop · other or unmapped | 45 | 3,372 | 9,244,371 | 387,354,914 |
| Desktop · other or unmapped | 59 | 2,434 | 13,776,726 | 485,290,947 |

The bundles linked 322 of 322 laptop child chat records and 12 of 12 desktop child chat records to journal session IDs. Of those IDs, 284 laptop and 12 desktop transcripts matched the project filter. The laptop directory was live during the study. Repeated runs produced equal worker aggregates, while the other-or-unmapped laptop totals grew between scans.

The script builds an in-memory `tool_events` table for each compact-delimited segment, keyed during ingestion by tool-use ID. Each paired row carries the tool and arguments, recorded result and metadata, error flag, request index and exposure count, and next assistant text plus tool arguments. It groups streamed assistant blocks by message ID and ends anchor lookahead at compaction or a new user prompt. Requests come from recorded `api-request` events, with distinct assistant responses as a fallback for transcripts without those events. No worker transcript needed that fallback. A compaction boundary or summary resets context and the previously seen Read set. The worker sample had 24 boundary or summary records. The replay estimates carry by segment, so request-specific context edits and provider cache behavior are outside this measurement.

Anchors are lexical references matched against each original result and its simulated replacement. Patterns cover paths, common symbol forms and backticked identifiers, line references, error codes, quoted strings and commit IDs. This detects concrete loss at replay time. Implicit references, plain prose paraphrases, and downstream recovery or failure are outside the measurement. Lexical matches in another part of the same result can also count as survival. Error and non-text results contribute to the denominator and are left intact.

- **R1.** Apply the 20,000-byte threshold to observed complete file text, using transcript line metadata and an omitted input limit. Keep the first 200 numbered lines and add a size and offset note. The script left 379 worker Read results with incomplete or non-text metadata untouched, and another four above-threshold Reads lacked a usable 200-line prefix or had fewer lines. The reported savings cover recorded, reconstructable text.
- **R2.** Recognize path-free `git diff` and `git show` via literal commands, including recognized revision and flag forms. Keep a reconstructed per-file stat, a 4,000-byte patch/output prefix and a replay pointer. The stat comes from observed patch headers and hunks or a recorded stat. It approximates Git's rendering. The parser excludes shell compounds and ambiguous revision/path arguments.
- **R3.** Match standalone `grep`, `rg`, `sed -n` and `cat` calls above 12,000 bytes. Keep a UTF-8-safe first 8,000 and last 2,000 bytes with omitted lines, bytes and a replay pointer. Shell compounds are outside this replay.
- **R4.** Require matching historical file size, mtime and complete text on a repeat within the segment. Neither current filesystem metadata nor equal content establishes historical mtime. One worker result had matching full content, which was measured separately as a proxy. This does not estimate savings from duplicate-read suppression already applied by Claude Code.
- **R5.** Replay one explicit scenario: retain up to 10 messages for default `read_chat`, one reply for `wait_for_turn`, and the last 4,000 UTF-8 bytes of each kept entry's text. Preserve status and pending-input fields and add a recovery hint. Explicit `read_chat` limits or offsets leave the result untouched. The window is parameterized because the scoped W4 source refers to W5 without specifying its values. Savings use the before/after byte delta under the same JSON serialization. The study measures only Claude Code calls recorded in these transcripts.

## Reproduce

From the repository root, run the following using the frozen M0 bundles and local journal directories. The desktop process reads its own transcripts and emits aggregate JSON over SSH.

```sh
python3 -I scripts/analytics/hook-replay.py \
  --claude-dir ~/.claude/projects \
  --bundle ~/Work/stash/v031-baseline/laptop \
  --journals ~/.mast/profiles/local/journals > /tmp/hook-replay-laptop.json

ssh -F ~/.ssh/config desktop 'python3 -I - --claude-dir ~/.claude/projects \
  --bundle ~/Work/stash/v031-baseline/desktop \
  --journals ~/.mast/profiles/local/journals' \
  < scripts/analytics/hook-replay.py > /tmp/hook-replay-desktop.json

python3 -I scripts/analytics/hook-replay.py --merge \
  /tmp/hook-replay-laptop.json /tmp/hook-replay-desktop.json
```

The merge recomputes survival and byte reduction from pooled counts and counts each changed result once in each pack comparison. The script reports aggregate counts only. Verification ran both hosts under Python isolated mode and exercised rule rewrites, UTF-8 cuts, compaction, streamed message grouping, explicit window overrides, lost-anchor counts and pack deduplication with synthetic inputs.
