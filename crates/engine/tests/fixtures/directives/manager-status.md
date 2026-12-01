# Manager status · MacBook takeover

## Goals and priorities
- Ship v0.3.0.

## Active work items and workers
- W5-T11: the coordinator owns it. Part 1 waits for W3-T5b; then parts 1+2; then pricing (b2); then parts 3–4.

## Decisions
- Landing order: W5-T12a before E2's 705a987d. T12a owns the reviewer launch-config default; 705a987d adds only the per-chat Verifier role on top (coordinator, 14:45Z).
- Item page layout: option A, with the Q2–Q4 defaults.
- Pricing controls go in the Space root Models section, with a "Prices synced" chip.
- Haiku 5.5, never Haiku 4.5, including the code constant.
- Token prices: fetched online, cached, synced weekly. Unknown models get an empty cost.

## Open questions
- Split W5-T12b and send the page redesign to the MacBook? (Required Action 45e3dcf1)
- The MacBook watchdog test result (10/10 + 5x) is still to come from David.
- Retry MacBook pairing (user).

## Standing preferences
- Haiku 5.5 rather than Haiku 4.5.
- The Manager coordinates and doesn't do the project work itself. Cargo runs on the desktop, except macOS tests on the MacBook.
- Desktop dev install of v0.3.0 waits until the release check or a quiet window.
- The user relays MacBook instructions through files in ~/Work/stash on the desktop.

## Recent user requests
1. "there are 24 follow up task shown in the queue, are we unable to start on any of them?"
2. "check w5-t11 status from the macbook"
