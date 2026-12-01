# Mast v0.3.1 token-efficiency investigation gates

INV-1 measured the December 1, 2026 M0 snapshots from laptop and desktop against the plan’s §4 entry thresholds. The branch base is `6e265f59ef83be46835760bc49f8d9b567602a1b`. The gates decide what work the baseline supports. The plan’s §5 post-landing verdicts require separate samples.

## Gate table

| Workstream | Verdict | Measurement and sample | Plan threshold |
|---|---|---|---|
| W1 · Render-check payload | **Pass on historical evidence. v0.3.0 sample empty.** | 0 calls in 4,385 v0.3.0 raw tool results. Historical laptop Claude transcripts had 27 calls, 375,746 B p50 and 18.12% of raw transcript tool bytes (21.37% of carried byte-requests in M0). | p50 >20,000 B or share >2%. |
| W2 · Earlier compaction | **Close the part 2 implementation gate for this baseline. Insufficient evidence on the intended build.** | 0 confirmed 200K-default Claude requests. In the broader v0.3.0 slice, 30 of 3,013 worker requests above 250k carried 3.03% of measured worker input. Reviewer identity is unavailable. Part 1 already landed. | ≥30% of worker-plus-reviewer input on requests >250k. |
| W3 · Fresh chats and swap discipline | **Pass.** | 9 reuse-qualified chats accounted for 165,042,191 of 354,110,007 tokens (46.61%) across 132 instance-chat pairs and 657 billing-filtered turns. Laptop workers alone had 7 qualifying chats out of 105, carrying 43.80% of worker tokens. | Top 10 reused chats carry ≥20% of tokens. The swap change still depends on W4 replay pointers. |
| W5 · Mast reply sizes | **Pass for five tools. Close two.** | 5 of 7 hit the raw-result gate across 4,385 results and 14,182,428 B on both hosts. Pass `read_current`, `wait_for_turn`, `read_chat`, `list_chats`, `list_friction`. Close `read_subtree` and `get_chat`. Per-tool samples below. | p50 ≥4,000 B or share ≥1%. |
| W6 · Instructions and scaffold | **Pass by plan.** | 4 apparent whole-file reads >300 lines and 0 whole-plan reads in 194 successful native Reads plus 11 simple shell cats, across 90 version-linked laptop Claude transcripts. The mixed-build scan found 66 and 3 respectively. | Apply at baseline. Keep each instruction after two weeks if its matching behavior falls ≥25%. |
| W7 · Polls and notices | **Close on observed rates.** | 10 instant waits and 35 auto-continue triggers against 3,013 worker requests (1.49% by event count). 0 observed against 393 orchestrator requests (0%). Build-poll ordering and successful wake handoffs lack coverage. | ≥5% of worker requests or ≥10% of coordinator requests. |

## Sources and build attribution

Both M0 bundles at `~/Work/stash/v031-baseline/{laptop,desktop}` passed their SHA-256 manifests. The desktop bundle and supporting telemetry were read over SSH. The M0 instrument at `36e044a1` reproduced the laptop bundle-only JSON byte-for-byte across two runs. The additional measurements used read-only queries of each host’s token database, bounded by its bundle manifest’s export time. Claude tool uses were joined by assistant message ID to the provider request measurement for version attribution. The desktop Claude transcript scan had no joined v0.3.0 tool results. Byte quantiles use nearest rank, as in M0.

Every one of the 6,046 exported measurement rows has `build_revision = unknown`. The exporter binary revision identifies the exporter, while the daemon that recorded a turn may be older. Version labels select the v0.3.0 slice, but cannot prove which named commit or default ran. No exported chat has an explicit TaskRole. The database’s `agentType` provides worker, orchestrator and other role proxies. Reviewer and Lead identity cannot be isolated reliably. These constraints apply to both hosts.

## W1 · Render output

The v0.3.0 diagnostics and version-linked transcripts both have zero render-check calls. Historical laptop raw diagnostics recorded 22 calls with 9,478,407 B total, 367,263 B p50, 680,483 B p90 and 2,359,368 B max. Their share was 9.35% of the 101,323,116 B of all raw results in laptop diagnostics up to export. The historical laptop transcript sample had a 2,359,073 B max and 11,101,927 B out of 61,265,506 B raw. Desktop historical diagnostics had four calls with 146 B p50 and 223 B max. Diagnostics and transcript observations overlap and are kept separate. Raw diagnostic bytes come from the harness response before transcript retention and cover the large payload even when the retained result is short. The tool-blob store has no standalone build-labelled call index suitable for a second denominator.

## W2 · Context above 200k and 250k

Among positive main context samples, the v0.3.0 label covered 5,750 Claude samples on laptop and 926 on desktop, all with the window unrecorded. No v0.3.0 Claude chat in the matched registry slice had a recorded explicit window. The laptop registry shows 13 Codex worker chats set to 200K, with 500 samples at an effective 190K and no samples above 200k. The 54 other Codex worker samples report 475K. Antigravity samples report 1,048,576, including chats with 200K or 500K registry choices. A 200K registry choice on those harnesses cannot establish the Claude cohort. The ingest delta confirms the v0.3.0 landing of the Claude default and per-worker subagent limits. Keep the existing 250K coordinator rule for Leads.

For the broader version-labelled slice, main request rows use measured `input` as request size. The following requests exceed each threshold strictly. The percentages weight by input tokens within each row's role.

| Role and host | Requests | Input tokens | >200k calls / input share | >250k calls / input share |
|---|---:|---:|---:|---:|
| Worker, laptop | 3,013 | 258,351,609 | 73 / 6.81% | 30 / 3.03% |
| Orchestrator, laptop | 393 | 46,743,469 | 62 / 31.42% | 18 / 10.27% |
| Main, laptop | 104 | 7,673,573 | 0 / 0% | 0 / 0% |
| Main, desktop | 369 | 35,611,343 | 0 / 0% | 0 / 0% |
| Title generator, laptop | 3 | 2,575 | 0 / 0% | 0 / 0% |
| Reviewer, either host | Unidentified | — | — | — |

The broader context-sample series includes observations without a matching provider request row. It measures occupancy rather than billed request input. For Claude worker samples with unrecorded windows, p50/p90 were 74,622/160,028 tokens, with 165 above 200k and 60 above 250k (n=4,770). For Claude orchestrator samples these were 100,068/226,021, with 116 and 28 above the thresholds (n=757). For Antigravity workers, p50/p90 were 161,459/279,565 with 175 and 87 above the thresholds (n=477). For Antigravity orchestrators they were 177,630/240,069 with 44 and 5 above (n=129). Laptop main-chat samples included 14 above 200k and none above 250k (n=301, spanning Claude and Antigravity). Desktop main-chat samples had zero above either threshold (n=926, Claude). The broader request and context slices do not resolve part 2 on the post-default build.

## W3 · Concentration

Sum input plus output from the billing-filtered v0.3.0 bundle rows by instance and chat. A reuse candidate has more than one observed item association in the snapshot or SQLite turn history, or over 100 main request rows in the version slice. Rank candidates by tokens and take up to ten. No billed chat had multiple observed item associations. Nine qualified on request count. Eight laptop chats carried 131,506,727 of 318,190,723 tokens (41.33%), and one desktop main chat carried 33,535,464 of 35,919,284 (93.36%). Worker-only sensitivity still clears the gate. The registry is a snapshot, item assignment history is incomplete, and 117 of the 132 billed chats had at least one version-matched main request row. For comparison the unrestricted top ten on laptop carried 152,953,760 tokens (48.07%).

## W5 · Payload breakdown

The primary gate uses raw `toolResult` diagnostics for both builds labelled v0.3.0 by their own hosts, pooled by tool suffix across Mast MCP namespaces. Share divides each tool’s bytes by all 14,182,428 raw result bytes, including non-Mast tools. The desktop adds 223 results to the denominator and no calls to these seven tool numerators. Transcript cross-checks use the version-linked Claude sample of 3,606 results and 8,236,351 B from the laptop. The raw result captures payloads before retention or transcript clipping.

| Tool | Raw n | Raw bytes | Raw p50 / p90 / max (B) | Raw share | Claude transcript n / p50 (B) | Decision |
|---|---:|---:|---:|---:|---:|---|
| `work_outline_read_current` | 20 | 149,604 | 5,677 / 14,586 / 17,913 | 1.05% | 17 / 3,357 | Pass |
| `wait_for_turn` | 38 | 240,923 | 4,864 / 15,048 / 24,527 | 1.70% | 29 / 4,751 | Pass |
| `read_chat` | 71 | 682,078 | 7,329 / 18,878 / 46,419 | 4.81% | 36 / 3,999 | Pass |
| `work_outline_read_subtree` | 13 | 32,286 | 1,811 / 4,169 / 8,543 | 0.23% | 17 / 755 | Close |
| `get_chat` | 25 | 93,014 | 2,911 / 10,931 / 16,429 | 0.66% | 19 / 1,904 | Close |
| `list_chats` | 29 | 310,116 | 2,246 / 40,031 / 136,294 | 2.19% | 12 / 3,886 | Pass |
| `list_friction` | 2 | 699,066 | 327,280 / 371,786 / 371,786 | 4.93% | 0 / — | Pass, small sample |

Transcript raw-byte share independently passes `wait_for_turn` (1.68%), `read_chat` (2.80%) and `list_chats` (1.48%). `read_current` clears only on the raw diagnostics, and `list_friction` has only two raw observations. A Mast-only diagnostic denominator (2,792,068 B) would also qualify `read_subtree` and `get_chat`. The table applies the plan’s share of all tool bytes.

## W6 · Whole reads

Scan Work-mast Claude transcripts before export. Count a successful native Read with no offset or limit or a single-file shell `cat` with no operators. Exclude visible truncation notices. Use numbered result lines for native Read and count output lines for shell cat. Classify plan and state reads by Markdown filename, including names such as `PLAN-R7.md`. This measures apparent whole reads from recognized commands. Compound shell, remote shell, document tools and unmarked truncation limit coverage.

In the version-linked slice 161 of 194 native Reads had offset or limit. The four large reads accounted for 119,243 B, and there were no recognized whole-plan or state reads. In historical laptop transcripts (329 files, 597 native Reads, 26 simple cats), 34 large reads accounted for 986,897 B, three plan reads for 135,420 B, and two state reads were observed. Historical desktop transcripts (71 files, 179 native Reads, 15 simple cats) had 32 large reads totaling 1,108,910 B and zero recognized whole-plan or state reads. A plan can also count as a large read. These are corpus counts. The follow-up should use comparable samples and task-normalized rates. A zero baseline for whole-plan reads provides no estimate of percentage improvement.

## W7 · Request overhead

Count retained `wait_for_turn` results with measured call-to-result latency ≤2,000 ms and turn records with the `Auto-continue` trigger. Use main provider request rows as denominators. The 38 version-labelled waits all had elapsed times. Ten fast waits appeared across five worker tasks, with up to four per task. Thirty-five auto-continue triggers appeared across five worker tasks, with up to twelve per task. The request denominators cover 39 worker tasks and three orchestrator tasks. The orchestrator agent type is the coordinator proxy. Event count divided by request count is an observed load ratio and can count multiple events for one request.

No `build_status` or `build_wait` call was observed in the version-labelled diagnostics or the scanned Claude transcripts. Same-job polls after a wait therefore remain unmeasured. One `run_command` result was recorded in the version-labelled diagnostics, with no linked evidence of a correctly ended turn. Missing event capture or missing request rows can change the ratios. On the observed denominators it would take 106 more worker events or 40 coordinator events to cross the thresholds. The revision-stamping defect remains a W7 follow-up from M0.

## §5 follow-up

For W1 and W5, collect at least 20 calls per targeted tool and check the next 10 landed tasks for losses. For W2 part 2 and W3, use the role-matched 20-landed-task or 14-day window if pursued, with explicit build, role and effective-window attribution for W2. W6 and W7 process verdicts use 20 landed tasks and do not block release. The windows can overlap if each chat records its flags. Apply the plan’s keep, re-tune and revert rules to the matched cohorts. A post-landing comparison with fewer than 10 landed tasks is insufficient evidence.
