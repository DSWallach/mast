# Perf-gate overrides

One line per install that skipped the gate: time, HEAD, reason.

- 2026-11-17T22:53:37Z 9a07243be3276852ea7621421cc1105b65aee963 Release 105 (9a07243be): Mikey OK'd 2026-11-17. Release tests fail only on environment load: a VM at ~290% CPU and fseventsd at ~100% made three diff_sync startup-settle tests (watch attach; 47 s alone at 104 vs 55 s at 105) and one 2 s harness read timeout fail; each passes alone. Soak vs 104 passed (CPU 5.2 vs 5.2 %, footprint 406 vs 432 MB, git/min 116 vs 112).
- 2026-11-25T18:25:20Z ac1714a5a0c2a7339e45b4b456d023fbd0c184cb David explicitly approved skipping the perf gate (Required Action a748096e, 2026-11-25) to install Scheduled pins and the Needs You formatting on the Mac while Fedora is offline. Targeted tests passed; full suites and soak to run on Fedora later.
- 2026-11-25T19:15:42Z 3be7d6fba90c7a497090c95f94d0dde654de3203 rolling 3be7d6fba: sidebar pin init on edge-less hosts; David approved override 2026-11-25; one pre-existing agent_tools test failure at base
- 2026-11-25T19:25:59Z 417d6d5afbc33f9c5b2910ca6d3a5be6acd17423 David said skip the perf gate (2026-11-25, Manager chat) to install Claude Allow once together with the sidebar pin init fix on the Mac while Fedora is offline. Targeted tests passed (claude:: 67, pending_approval, sidebar_preferences, edge_less_host_initializes); full suites and soak not run.
- 2026-11-25T21:37:58Z d7f440e36bf4006f965106acba0c9928fe911053 David approved skipping (RA e5f9396a, 2026-11-25): Mac build while Fedora is offline; approval-mode fixes + E2E Phase 3
- 2026-12-01T05:58:54Z 86dff674242757db136f1a95b2d568b97153adc5 David override 2026-12-01; gates still running
- 2026-12-04T17:56:22Z 1af1895ea8a0ddb8a3d1b984a1da27dfbc568c2e land-main: David via Masts Manager: land 0.3.28 despite 4 flaky engine tests in release runs rbg-land-b-5 and rbg-land2-b-1 (symbols::checkout_index_budget_and_no_changes, work_outline_launch::a_successor_takes_each_held_row_exactly_once, agent_tools::delayed_old_session_closure_cannot_settle_a_newly_dispatched_reminder, work_outline_launch::a_forwarded_held_row_does_not_wake_the_successor; assigned to bug fe223e16). All other tests passed (mast-ui 3905/3905 in both runs); this branch changes scripts and docs only.
- 2026-12-04T19:05:23Z dff0b94677a8aa993ad69b108a693f252cbe7382 land-main: Fast-tracked by David 2026-12-04: registry snapshot save fix incl. ledger-mark race fix; targeted tests run, re-review deferred to bug 7e06ebc6
- 2026-12-04T19:13:00Z 1411a668fbdec2983737f119fcd00e2d796c24af linux install: per land-main override 1411a668fbdec2983737f119fcd00e2d796c24af: fast-tracked by David 2026-12-04
- 2026-12-05T04:53:38Z 22cb730ea6e53136fad7583c892e06e603479fc5 land-main: David 2026-12-05: land all the fixes now, skip all gates
- 2026-12-05T05:13:18Z f91458b7364a28d23c67fba4221d7d77931c4c1d land-main: David 2026-12-05: land all the fixes now, skip all gates
- 2026-12-05T05:16:34Z e32c82035d2aaace450f4c201f690d2f2c4f6bae linux install: v0.3.32 landed via land-main override e32c82035 (gates skipped by David 2026-12-05); binary built from f91458b73, same tree minus the override note
