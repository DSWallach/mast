# Mast v0.3.1 token-efficiency investigation gates

INV-1 measured the December 1, 2026 M0 snapshots from laptop and desktop against the plan’s §4 entry thresholds. The branch base is `6e265f59ef83be46835760bc49f8d9b567602a1b`. The gates decide what work the baseline supports. The plan’s §5 post-landing verdicts require separate samples.

## Gate table

| Workstream | Verdict | Measurement and sample | Plan threshold |
|---|---|---|---|
| W1 · Render-check payload | **Unmeasured on v0.3.0. Historical evidence passes.** | 0 calls in 4,385 v0.3.0 raw tool results. Historical laptop Claude transcripts had 27 calls, 375,746 B p50 and 18.12% of raw transcript tool bytes (21.37% of carried byte-requests in M0). | p50 >20,000 B or share >2%. |
| W2 · Earlier compaction | **Close the part 2 implementation gate for this baseline. Insufficient evidence on the intended build.** | 0 confirmed 200K-default Claude requests. In the broader v0.3.0 slice, 30 of 3,013 worker requests above 250k carried 3.03% of measured worker input. Reviewer identity is unavailable. Part 1 already landed. | ≥30% of worker-plus-reviewer input on requests >250k. |
| W3 · Fresh chats and swap discipline | **Pass.** | 9 reuse-qualified chats accounted for 165,042,191 of 354,110,007 tokens (46.61%) across 132 instance-chat pairs and 657 billing-filtered turns. Laptop workers alone had 7 qualifying chats out of 105, carrying 43.80% of worker tokens. | Top 10 reused chats carry ≥20% of tokens. The swap change still depends on W4 replay pointers. |
| W5 · Mast reply sizes | **Pass for three tools. Close three. One unmeasured.** | Across 3,606 version-linked Claude results (8,236,351 B), `wait_for_turn`, `read_chat` and `list_chats` pass. Close `read_current`, `read_subtree` and `get_chat`. `list_friction` had zero transcript calls. | p50 ≥4,000 B or share ≥1%. |
| W6 · Instructions and scaffold | **Pass by plan.** | 4 apparent whole-file reads >300 lines and 0 whole-plan reads in 194 successful native Reads plus 11 simple shell cats, across 90 version-linked laptop Claude transcripts. The mixed-build scan found 66 and 3 respectively. | Apply at baseline. Keep each instruction after two weeks if its matching behavior falls ≥25%. |
| W7 · Polls and notices | **Provisional close.** | 39 distinct worker turns with a successful instant wait or an auto-continue against 3,013 worker requests (1.29%). 0 observed against 393 orchestrator requests (0%). Build-poll ordering and successful wake handoffs lack coverage. | ≥5% of worker requests or ≥10% of coordinator requests. |

## Sources and build attribution

Both M0 bundles at `~/Work/stash/v031-baseline/{laptop,desktop}` passed their SHA-256 manifests. The desktop bundle and supporting telemetry were read over SSH. The M0 instrument at `36e044a1` reproduced the laptop bundle-only JSON byte-for-byte across two runs. The additional measurements used read-only queries of each host’s token database, bounded by its bundle manifest’s export time. Claude tool uses were joined by assistant message ID to the provider request measurement for version attribution. The desktop Claude transcript scan had no joined v0.3.0 tool results. Byte quantiles use nearest rank, as in M0.

Every one of the 6,046 exported measurement rows has `build_revision = unknown`. The exporter binary revision identifies the exporter, while the daemon that recorded a turn may be older. Version labels select the v0.3.0 slice, but cannot prove which named commit or default ran. No exported chat has an explicit TaskRole. The database’s `agentType` provides worker, orchestrator and other role proxies. Reviewer and Lead identity cannot be isolated reliably. These constraints apply to both hosts.

## W1 · Render output

The v0.3.0 diagnostics and version-linked transcripts both have zero render-check calls. Version-labelled turn windows ran from November 30 17:21:29 through December 1 21:14:01 on laptop and from November 30 15:41:48 through 17:02:38 on desktop (2026, UTC). The exports cut off on December 1 at 21:14:17 and 21:14:22, respectively.

Historical laptop raw diagnostics recorded 22 calls on turns from November 18 15:06:23 through November 29 16:59:05 UTC, with 9,478,407 B total, 367,263 B p50, 680,483 B p90 and 2,359,368 B max. Those calls were 9.35% of the 101,323,116 B of all raw results in laptop diagnostics up to export. The historical laptop transcript results span November 29 13:35:09 through 17:06:41 UTC (27 calls, 2,359,073 B max, 11,101,927 B out of 61,265,506 B raw in the corpus). Desktop historical diagnostics had four calls on turns from November 24 17:11:51 through November 28 08:14:54 UTC, with 146 B p50 and 223 B max. Desktop transcripts matched three historical results with 146 B p50. Diagnostics and transcript observations overlap. The tool-blob store has no standalone build-labelled call index suitable for another denominator.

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

The gate uses Claude transcript result bytes as specified by the plan. The version-linked sample is 3,606 results and 8,236,351 B from 90 laptop transcript files, with zero version-linked results on desktop. The transcript share includes all matched tools. Raw diagnostics provide a supporting view before retention or transcript clipping. This denominator includes all 4,385 raw results and 14,182,428 B across both hosts. Desktop supplied 223 of the raw results, with zero calls to these seven tools.

| Tool | Transcript n | Transcript bytes | Transcript p50 (B) | Transcript share | Gate |
|---|---:|---:|---:|---:|---|
| `work_outline_read_current` | 17 | 76,507 | 3,357 | 0.93% | Close |
| `wait_for_turn` | 29 | 138,056 | 4,751 | 1.68% | Pass |
| `read_chat` | 36 | 230,634 | 3,999 | 2.80% | Pass |
| `work_outline_read_subtree` | 17 | 26,300 | 755 | 0.32% | Close |
| `get_chat` | 19 | 60,939 | 1,904 | 0.74% | Close |
| `list_chats` | 12 | 122,225 | 3,886 | 1.48% | Pass |
| `list_friction` | 0 | 0 | — | Unmeasured | Unmeasured |

| Tool | Raw diagnostics n | Raw bytes | Raw p50 / p90 / max (B) | Raw share |
|---|---:|---:|---:|---:|
| `work_outline_read_current` | 20 | 149,604 | 5,677 / 14,586 / 17,913 | 1.05% |
| `wait_for_turn` | 38 | 240,923 | 4,864 / 15,048 / 24,527 | 1.70% |
| `read_chat` | 71 | 682,078 | 7,329 / 18,878 / 46,419 | 4.81% |
| `work_outline_read_subtree` | 13 | 32,286 | 1,811 / 4,169 / 8,543 | 0.23% |
| `get_chat` | 25 | 93,014 | 2,911 / 10,931 / 16,429 | 0.66% |
| `list_chats` | 29 | 310,116 | 2,246 / 40,031 / 136,294 | 2.19% |
| `list_friction` | 2 | 699,066 | 327,280 / 371,786 / 371,786 | 4.93% |

Raw diagnostics show larger replies for `read_current` and two large `list_friction` replies. The sample supports collecting transcript evidence for `list_friction` before assigning its gate.

## W6 · Scaffold retention baselines

Scan Work-mast Claude transcripts before export. Count a successful native Read with no offset or limit or a single-file shell `cat` with no operators. Exclude visible truncation notices. Use numbered result lines for native Read and count output lines for shell cat. Classify plan and state reads by Markdown filename, including names such as `PLAN-R7.md`. This measures apparent whole reads from recognized commands. Compound shell, remote shell, document tools and unmarked truncation limit coverage.

In the version-linked slice 161 of 194 native Reads had offset or limit. The four large reads accounted for 119,243 B, and there were no recognized whole-plan or state reads. In historical laptop transcripts (329 files, 597 native Reads, 26 simple cats), 34 large reads accounted for 986,897 B, three plan reads for 135,420 B, and two state reads were observed. Historical desktop transcripts (71 files, 179 native Reads, 15 simple cats) had 32 large reads totaling 1,108,910 B and zero recognized whole-plan or state reads. A plan can also count as a large read. These are corpus counts. The follow-up should use comparable samples and task-normalized rates. A zero baseline for whole-plan reads provides no estimate of percentage improvement.

| Instruction | Baseline for the two-week retention check |
|---|---|
| Run `git diff --stat` before a full diff | 31 of 81 (38.27%) version-linked full diff calls lacked a preceding stat in the same transcript since its last full diff. A command scan recognized 94 stat calls. It checks ordering within the transcript and does not equate paths or commit ranges. |
| Delegate exploration to a Haiku Explore subagent | 377 version-linked main-chat search calls, counting native Grep/Glob and shell commands beginning with `rg`, `grep` or `find`. The joined slice had zero observed subagent searches and zero version-linked Agent/Task calls with an Explore subtype. Use main-chat searches per matched task for the reduction and track Explore launches with a recorded Haiku model as coverage. Subagent activity without a joined provider message remains outside the sample. |
| Use a fresh worker chat per item | 108 item-linked child worker chats across 44 items (353 version-labelled turn records). For 103 chats (95.37%), the earliest retained turn was v0.3.0 with `sessionStart=fresh`. The other five were tracked before the slice and also had a first retained turn marked fresh. Zero chats showed multiple item associations in the v0.3.0 records. Use carry-in chats per matched task as a proxy and check recorded cross-item reuse separately. Resuming a chat on the same item can contribute to carry-in. Zero observed cross-item reuse provides no estimate of percentage improvement. |

## W7 · Request overhead

Count retained `wait_for_turn` results with measured call-to-result latency ≤2,000 ms and turn records with the `Auto-continue` trigger. Deduplicate by recorded turn ID before dividing by main provider requests. The 38 version-labelled waits all had elapsed times. Ten fast waits spanned eight worker turns across five tasks, with up to four calls per task. One call errored. Seven distinct turns had a successful fast wait. Thirty-five auto-continue triggers appeared across five worker tasks, with up to twelve per task. Three of those turns also had a successful fast wait. The union is 39 distinct worker turns (39/3,013 = 1.29%). Including the error raises it to 40 (1.33%). The request denominators cover 39 worker tasks and three orchestrator tasks. The orchestrator agent type is the coordinator proxy.

No `build_status` or `build_wait` call was observed in the version-labelled diagnostics or the scanned Claude transcripts. Same-job polls after a wait remain unmeasured. One `run_command` result was recorded in the version-labelled diagnostics, with no linked evidence of a correctly ended turn. The close is provisional until wake coverage can be audited. On the observed denominators, 112 more distinct worker turns or 40 coordinator turns would cross the respective thresholds. The revision-stamping defect remains a W7 follow-up from M0.

## §5 follow-up

For W1 and W5, collect at least 20 calls per targeted tool and check the next 10 landed tasks for losses. For W2 part 2 and W3, use the 20-landed-task or 14-day window if pursued, with explicit build, role and effective-window attribution for W2. W6 and W7 process verdicts use 20 landed tasks and do not block release. Match every post-landing cohort to the baseline by role and task class. Task class was unrecorded in these exports, so a class-matched verdict needs new records. The windows can overlap if each chat records its flags. Apply the plan’s keep, re-tune and revert rules to the matched cohorts. Record insufficient evidence for a post-landing comparison with fewer than 10 landed tasks, and keep the feature flagged off by default.
