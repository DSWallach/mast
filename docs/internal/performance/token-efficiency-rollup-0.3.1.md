# Mast 0.3.1 token-efficiency measurement rollup

Release-gate snapshot, December 2, 2026. Every v0.3.1 item has landed; the final integration head is `88a351157`. Phase 1 audited `0365ed7d3`. The candidate telemetry comes from the earlier laptop build `53f436639`, whose package version was still 0.3.0. No build at the final head has run live, so every post-landing comparison below is still from the `53f436639` candidate or from fixtures.

## Cached input per landed task

The [M0 baseline](token-efficiency-baseline-0.3.1.md) and the interim candidate below use the same bundle-only [report](../../../scripts/analytics/token-efficiency-report.py). The candidate came from a checksum-verified December 2 laptop export narrowed to rows carrying `53f436639` in `build.revision`. This selects 284 measurement rows and 194 turns after billing deduplication. The desktop export has zero revision-attributable candidate rows.

| Laptop role and class | M0 cache-read tokens/task, median / mean | M0 cache-covered / tracker-done | Interim cache-read tokens/task, median / mean | Interim cache-covered / tracker-done |
|---|---:|---:|---:|---:|
| Implementer, class unrecorded | 22,326,538 / 22,783,480 | 4 / 4 | 547,902 / 547,902 | 1 / 5 |
| Role and class unrecorded | 2,134,054 / 3,673,249 | 24 / 25 | 3,406,144 / 3,631,658 | 4 / 7 |

**Overall verdict — insufficient evidence.** Neither export has outcome-confirmed landings. The report falls back to Tracker status, and only 5 of 12 interim Tracker-done tasks have complete cache data. Both classes are unrecorded, explicit role coverage is absent, and the candidate covers only the part of each task observed at that revision. Cache-unknown turns are excluded from these task statistics. The release comparison needs whole landed tasks, matched by role, task class and feature settings, with request counts, review rounds, escalations and attributable defects. M0's SQLite-enriched Worker row has cache coverage of 24/25 Tracker-done tasks, while its Orchestrator row has zero landed tasks.

## Workstream verdicts

| Workstream | Evidence through Phase 1 | Verdict |
|---|---|---|
| M0 | 512 laptop and 145 desktop baseline turns. Revision stamping code and integration test landed. Laptop export carries candidate revision on 284 measurements. Desktop live records still lack a known revision. | Baseline available with attribution gaps. |
| W1 render output | Historical Claude transcripts had 27 results at 375,746 B median. The cap and stubbed UI route landed. Zero measured calls in the v0.3.0 investigation cohort. | Insufficient evidence for the live tool-byte share. |
| W2 context and compaction | Part 1 is in v0.3.0. INV-1 attributed 3.03% of input to the 30 of 3,013 worker requests over 250k and identified zero confirmed 200K-default Claude requests. Part 2 (early compaction at 85% of any effective window, Claude and Codex) landed. The §5 targets (p90 < 220k, cached input −20%, requests per task ≤ +5%) have no post-landing sample: 0 landed tasks at the final head. | Insufficient evidence. |
| W3 swap discipline | Nine reuse-qualified chats accounted for 46.61% of input plus output in 657 baseline turns. Earlier worker swaps and one-chat-per-item guidance landed. | Baseline gate passed. Post-landing verdict insufficient. |
| W4 hook pack and replay | [Offline replay](hook-replay-0.3.1.md) had 2.009% pre-gate savings, with 0% qualifying. | Cancelled December 2. |
| W5 tool replies | INV-1 found three eligible tools in 3,606 version-linked results. Implementation landed; 0 post-landing calls measured. | Insufficient evidence. |
| W6 read discipline | Interim report has 19 laptop sessions and zero desktop sessions. No qualifying landed-task sample established. | Insufficient evidence. Process measurement is non-blocking. |
| W7 polling and notices | Baseline overhead was 39/3,013 Worker turns and 0/393 Orchestrator turns. Assigned-worker continuation fix, job-completion wake and build-wait status landed. 0 post-landing turns measured. | Insufficient evidence for a post-landing impact. |
| W8 offline ML | No A.1/B.1 experiment results. | Cancelled December 2. |
| W9-A and L6 launch and catalog | L1 and L6 landed. W9 reported one patched headless smoke at 18,755 → 9,231 initial tokens in 200K mode. L6 fixture deferred-tool load fell by 730 tokens across three tools. | Insufficient evidence for integrated live startup and tool-loss checks. |
| W9-B settings and memory | L2 and L4 fixture results are in INV-3. Landed; 0 post-landing fresh chats measured. | Insufficient evidence. |
| W10 profiles | A/B/D landed. INV-4 sampled 10 Spaces, with Tier 1 fixture slices of 923–1,311 tokens and Tier 2 slices of 1,501–1,889. W10-C (settings panel) landed. 0 post-landing Spaces measured. | Insufficient evidence for net live instruction bytes or missing-rule reviews. |

The investigation tables give thresholds and sample definitions. [INV-1](thresholds-0.3.1.md), [W6 interim](w6-measurement-0.3.1.md), [INV-3](fresh-chat-starting-load-0.3.1.md), [INV-4](context-profiles-0.3.1.md).

For the final comparison, capture both hosts after the release build is running and record the build revisions and feature settings. Collect 20 per-call observations or 10 fresh chats per targeted role plus 10 landed tasks for the loss check. For in-task behaviour, collect 20 landed tasks per targeted role or stop after 14 days, recording insufficient evidence below 10. Compare the covered cohorts and record the verdict, sample size and default for each setting in the release handoff.

## Release verdicts (REQ-88)

Every kept workstream (M0, W1, W2, W3, W5, W6, W7, W9, W10) has a verdict and sample size in the table above. None reaches a measured keep: each is **insufficient evidence** after landing, because no build at `88a351157` has run long enough to collect the samples described above. No workstream has evidence of a regression, so every v0.3.1 setting ships at its landed default. W4 and W8 were cancelled on December 2 and are not measured.
