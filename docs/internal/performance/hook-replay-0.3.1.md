# Mast v0.3.1 offline hook replay

**W4 decision.** Keep the hook pack off. None of the simulated rules cleared its individual gate in the pooled child-worker sample. All modeled candidates together would have saved **2.009%** of carried tool bytes before applying the survival gates. The qualifying pack saves **0%**, against the **10%** requirement. R4 lacks historical file-stat evidence. The R5 results cover two Claude Code scenarios and inform W5.

## Results

The reduction denominator is all paired tool output carried in the worker cohort, including output the rules leave intact. A carried byte-request is one UTF-8 result byte carried into one later recorded request in the same uncompacted segment. Raw savings count each dropped byte once. The study applies the ≥3% carried reduction gate and the per-rule survival gate jointly.

| Rule | Results changed | Raw bytes saved | Carried byte-requests saved | Carried reduction | Anchors surviving | Survival gate | Verdict |
|---|---:|---:|---:|---:|---:|---:|---|
| R1 · first 200 lines of the requested Read slice | 38 | 1,074,218 | 25,212,307 | 0.721% | 164/231 (71.00%) | 99.5% | Both gates fail |
| R2 · Git stat and 4 kB prefix | 5 | 61,245 | 1,397,073 | 0.040% | 28/37 (75.68%) | 98% | Both gates fail |
| R3 · shell reader head and tail | 23 | 169,893 | 7,419,484 | 0.212% | 40/51 (78.43%) | 98% | Both gates fail |
| R4 · stat-verified unchanged Read | 0 | 0 | 0 | 0% observed | Unmeasurable | 99.5% | Insufficient evidence |
| R4 · identical full-content proxy | 1 | 9,882 | 19,764 | 0.0006% | No anchors observed | 99.5% | Insufficient evidence |
| R5 · Mast chat response windows | 22 | 351,103 | 36,185,340 | 1.035% | 51/78 (65.38%) | 98% | Both gates fail |

The wider R5 scenario changed 22 of 67 textual `wait_for_turn` results. All 89 textual worker `read_chat` calls supplied an explicit limit or offset and were outside the default-window replay. The tighter R5 scenario changed 35 waits, saved 37,255,316 carried byte-requests (1.066%), and preserved 171/202 anchors (84.65%). With that scenario the full candidate pack saved 2.040% before gates. The comparison cohort had 13 textual default `read_chat` calls, of which the wider and tighter settings changed one and ten, respectively. That comparison supplies no worker gate evidence.

R1 saved 10.14% of desktop worker carried bytes across the 12 linked desktop transcripts and preserved 64/88 anchors (72.73%). Laptop R1 saved 0.52% and preserved 100/143 anchors (69.93%).

### Lost anchors by class

Each cell counts distinct class/value pairs per changed result that were present before replay, referenced by the next assistant response or its tool arguments, and absent from the retained text and summary. A value can qualify under two classes, such as a backticked symbol. Every changed worker result had a later assistant response eligible for scoring.

| Rule | Paths | Symbols | Line numbers | Error codes | Quoted strings | Commit IDs |
|---|---:|---:|---:|---:|---:|---:|
| R1 | 7 | 51 | 1 | 0 | 8 | 0 |
| R2 | 1 | 7 | 0 | 0 | 1 | 0 |
| R3 | 2 | 8 | 0 | 0 | 1 | 0 |
| R5 · wider | 10 | 4 | 5 | 1 | 4 | 3 |
| R5 · tighter | 12 | 4 | 5 | 1 | 4 | 5 |

R1 and R2 can discard identifiers and references outside the retained prefix. R3 can drop matches from the middle of the result. R5 can lose all six measured classes when dropping old replies or clipping a reply. Exact R4 had no qualifying result, and the single changed proxy result had no detectable anchor to score.

## Corpus and replay

Replay used Claude Code JSONL files under the M0 `Work-mast` project-directory filter (baseline `36e044a1`). All 334 M0 candidate child chats lacked a bundle role. The replay now requires both bundle parentage and a local turn-usage record for the same chat with `context.agentType = worker` and a nonempty `context.parentChatId`. It joins those chat IDs to native Claude session IDs via session-start journal events. The parent IDs agree in both sources for 131 of the 294 role-confirmed laptop chats and all 12 desktop chats. The join uses the two sources as evidence of child status, with no inference about the exact parent identity. The cohort still lacks direct evidence of the `requiredReport` flag, so the gate describes recorded child workers and cannot establish coverage of the exact autonomous-hook eligibility criterion.

| Host and cohort | Transcripts | Paired results | Raw bytes | Carried byte-requests |
|---|---:|---:|---:|---:|
| Laptop · role-confirmed child workers | 284 | 14,610 | 52,119,877 | 3,421,302,316 |
| Desktop · role-confirmed child workers | 12 | 593 | 3,088,828 | 73,790,399 |
| Pooled role-confirmed child workers | 296 | 15,203 | 55,208,705 | 3,495,092,715 |
| Laptop · other or unmapped | 47 | 3,459 | 9,365,662 | 395,993,593 |
| Desktop · other or unmapped | 59 | 2,434 | 13,776,726 | 485,290,947 |

Turn telemetry confirmed 294 of 322 laptop candidates and 12 of 12 desktop candidates. All confirmed chat IDs had a journal link. The Claude directory filter matched 284 laptop and 12 desktop transcripts. The laptop supplies 97.9% of the pooled carried-byte denominator. Desktop estimates rely on a small sample and the pooled result is laptop-dominated. These historical hosts, sessions and harness do not establish representativeness for all autonomous workers. The comparison cohort includes other and unmapped transcripts. The transcript directories were live during scans. The usage databases were opened read-only and immutable, so uncheckpointed WAL rows were excluded.

The script builds an in-memory `tool_events` table for each compact-delimited segment, keyed during ingestion by tool-use ID. Each paired row carries the tool and arguments, recorded result and metadata, error flag, request index and exposure count, and next assistant text plus tool arguments. It groups streamed assistant blocks by message ID and ends anchor lookahead at compaction or a new user prompt. Requests come from recorded `api-request` events, with distinct assistant responses as a fallback for transcripts without those events. No worker transcript needed that fallback. A compaction boundary or summary resets context and the previously seen Read set. The worker sample had 24 boundary or summary records. The replay estimates carry by segment, so request-specific context edits and provider cache behavior are outside this measurement.

Anchors are lexical references matched against each original result and its simulated replacement. Patterns cover paths, common symbol forms, backticked identifiers, and plain identifiers mentioned in the next response that match declarations in the original result. A cited line number counts only where the result contains a numbered output line, a file-and-line citation or an explicit textual line reference. Coincident numeric literals receive no credit. Path association for bare numbered lines, implicit references, and plain symbols outside the declaration patterns remain imperfect. This detects concrete loss at replay time. Implicit references, plain prose paraphrases, and downstream recovery or failure are outside the measurement. Lexical matches in another part of the same result can also count as survival. Error and non-text results contribute to the denominator and are left intact.

- **R1.** Keep the first 200 numbered lines from the requested offset for an unlimited Read when observed text exceeds 20,000 bytes. For a partial slice, the observed slice size is a lower bound on file size. Shorter slices may belong to large files and lack enough evidence to apply this threshold. Five above-threshold Reads lacked a usable prefix or had at most 200 lines.
- **R2.** Recognize literal path-free `git diff` and `git show` with recognized revision and flag forms, including ordinary two-dot and three-dot branch ranges. Keep a reconstructed per-file stat, a 4,000-byte prefix and a replay pointer. The stat approximates Git's rendering from the observed patch or stat. Shell compounds and ambiguous single bare branch/path arguments remain outside replay.
- **R3.** Match standalone `grep`, `rg`, `sed -n` and `cat` calls above 12,000 bytes, including quoted regex alternation. Keep a UTF-8-safe first 8,000 and last 2,000 bytes with omitted lines, bytes and a replay pointer. Shell compounds remain outside replay.
- **R4.** Require matching historical file size and mtime plus identical content from the same slice. This covers partial repeats with matching slice evidence. One worker result had matching content but lacked historical stat evidence and is reported as a proxy. Deleting every observed same-path repeat within each compact-delimited worker segment would save at most 117,406,537 carried byte-requests (3.359%, 181 results). This intentionally includes partial, changed and error results and assumes a zero-byte replacement. The bound exceeds the 3% threshold, so the savings gate remains unproven for R4. Historical stat evidence is needed to resolve it.
- **R5.** The wider scenario keeps up to 10 default `read_chat` messages and one `wait_for_turn` reply, with the last 4,000 UTF-8 bytes per kept text entry. The tighter scenario uses four messages, one reply and 2,000 bytes per entry. Both preserve status and pending-input fields and add a recovery hint. The scenarios are sensitivity checks because the scoped W4 source refers to W5 without specifying its values. Savings use the before/after byte delta under the same JSON serialization. Default worker `read_chat` and other harnesses remain untested.

## Reproduce

From the repository root, run the following using the frozen M0 bundles and local journal directories. The desktop process reads its own transcripts and emits aggregate JSON over SSH.

```sh
python3 -I scripts/analytics/hook-replay.py \
  --claude-dir ~/.claude/projects \
  --bundle ~/Work/stash/v031-baseline/laptop \
  --usage-db ~/.mast/profiles/local/token-usage.sqlite3 \
  --journals ~/.mast/profiles/local/journals > /tmp/hook-replay-laptop.json

ssh -F ~/.ssh/config desktop 'python3 -I - --claude-dir ~/.claude/projects \
  --bundle ~/Work/stash/v031-baseline/desktop \
  --usage-db ~/.mast/profiles/local/token-usage.sqlite3 \
  --journals ~/.mast/profiles/local/journals' \
  < scripts/analytics/hook-replay.py > /tmp/hook-replay-desktop.json

python3 -I scripts/analytics/hook-replay.py --merge \
  /tmp/hook-replay-laptop.json /tmp/hook-replay-desktop.json
```

For the tighter scenario, add `--chat-messages 4 --message-bytes 2000` on both hosts and merge those aggregates separately.

The merge recomputes survival and byte reduction from pooled counts and counts each changed result once in each pack comparison. The script reports aggregate counts only. Verification ran both hosts under Python isolated mode and exercised rule rewrites, UTF-8 cuts, compaction, streamed message grouping, explicit window overrides, lost-anchor counts and pack deduplication with synthetic inputs.

The review rerun also checked quoted alternation, pipeline exclusion, path-free branch ranges, offset Reads, partial repeats with synthetic file stats, plain-symbol loss, and line-number loss when the number survives only as a literal.
