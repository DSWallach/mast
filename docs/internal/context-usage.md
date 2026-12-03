# Context usage

Every selected conversation has a context ring beneath its composer, including
project-less and remote conversations. Hovering shows measured tokens and
remaining capacity. The ring turns amber at 75% and red at 90%; its drawing clamps
at a full circle while the label preserves over-capacity measurements. A dash
means the harness has not reported enough data to calculate a percentage. Measured
zero is displayed as 0%.

The host normalizes context occupancy separately from billing `Usage` events:

| Harness | Measurement |
| --- | --- |
| Claude Code | Latest parent assistant message's input plus cache-read/cache-creation tokens; capacity from that model's result metadata. Aggregate result billing and child agents are excluded. |
| Codex | Latest model call (`tokenUsage.last`), with `modelContextWindow`; never the cumulative thread total. |
| OpenCode | Latest parent assistant message's total, or input/output/cache counts; capacity from the advertised provider/model catalog. Empty in-progress placeholders do not clear a measurement. |
| ACP (Devin, Grok, Hermes, pi) | `usage_update.used` and advertised capacity when the agent reports them. |
| Cursor | The pinned SDK exposes billed per-turn counts, not context occupancy. The shared control shows unavailable. |
| Mock / older hosts | Unavailable until a context snapshot is supplied. |

Claude models with a Context Window choice, and Codex models (below their window,
plus their own default and maximum), offer 250K, 500K, 750K and 1M, with Claude's
"Default (set by Claude)" and 200K first. Other harnesses keep their own lists (Antigravity
128K to 1M; folded 1M rows 200K and 1M); the limit applies to all of them because
their ids parse as token counts. The chosen limit is the
one in effect: the meter and the automatic handoff measure tokens against
`min(limit, reported window)`, read from the chat's stored `contextWindow` at
display and decision time, so an edit on an existing chat moves the ring at once
and the handoff thresholds (80% checkpoint, 92% forced) at the next completed
turn. A limit never widens the reported window. The edit also restarts the
harness runtime on the next turn (the runtime configuration includes the model
options) and resumes the same session.

For Claude, an explicit pick is always stored. Any limit above 200K adds the
`[1m]` model suffix; any limit below 1M sets `CLAUDE_CODE_AUTO_COMPACT_WINDOW`
to the limit, because the CLI keeps natively 1M models (Opus 5.5) at 1M whatever
`CLAUDE_CODE_DISABLE_1M_CONTEXT` says and only the auto-compact window makes the
session stop at the limit. The Claude catalog's default choice
is "Default (200K)": with it, or with no stored choice at all, the harness runs the
same 200K session (`CLAUDE_CODE_DISABLE_1M_CONTEXT=1`, compact window 200K). The
window is never left to the CLI, which on its own gives Opus 5.5 and Sonnet 5.5 a
1M window and compacts only near 870K; composer chats, scheduled tasks and
`create_chat` without a work item all ran at 1M that way until 0.3.0. The harness
also holds the window it reports to the limit in force: the CLI reports the
model's window (1M for a `[1m]` or natively 1M model) whatever its compact window
is, so the recorded window is `min(reported, limit)` and the meter, the automatic
hand-off and the context-swap governor measure against the real cap even when the
chat stored no choice. `200k` means 200,000 (1M off, compact window 200K,
no suffix). It is a listed choice again because it is the window a Claude
work-item launch (worker, reviewer, role chat, hand-off successor) gets when it
chooses none: 200K replaced the earlier 250K default after the Nov 29–30 2026
token spike (plan artifact `f83291625e62efb0613c4ca8352ea0c9`), since 250K needs
the `[1m]` suffix, bills every request above 200K at the long-context rate and
lets the chat's subagents inherit the 1M model. Pass `contextWindow` (`250k`,
`500k`, `750k`, `1m`) on `create_chat` or `hand_off_orchestrator`, or pick it in
the composer, to run larger. Codex receives the limit as
`model_context_window` on thread start and resume. An older host's catalog has no
such choice and keeps the 200K default.

Claude Code receives `--autocompact` at 85% of the configured window for
autonomous worker and review runs whose window is below the model's full
window. The launch keeps the model suffix and clears
`CLAUDE_CODE_AUTO_COMPACT_WINDOW` because Claude Code gives that override
precedence over the flag. The flag sets Claude Code's compaction window, and
the CLI applies its own reserve. Mast adds an automatic `PreCompact` hook
through the run's existing `--settings` argument. The hook script lives in
a private directory for the lifetime of the run and is mode `0600` on Unix.

The hook runs as `sh "$MAST_CLAUDE_PRECOMPACT_SCRIPT"`, so it needs `sh`;
Windows is not supported for autonomous Claude workers (a missing `sh` fails
the hook without blocking compaction, and the custom summary instructions are
lost). Whether Claude Code actually uses the hook's stdout as compaction
instructions is **unverified**: the smoke test confirms the launch, both hooks
running, and the base SHA surviving the summary, not that the hook text
shaped it. The existing swap tiers at 55% and 70% usually fire before the 85%
compaction, so it acts as a backstop.

Early compaction is harness-neutral: the engine marks every autonomous worker
and review run (`autonomous_leaf`) on any harness, and each adapter maps the
shared 85% threshold (`compaction::threshold_tokens`) onto its own setting.
Claude Code uses `--autocompact`; Codex gets `model_auto_compact_token_limit`
in the thread `config` when the run has a selected window. The other adapters
(Cursor, OpenCode, ACP, Antigravity) have no native compaction setting, so they
ignore the marker and keep their own behavior until one exists. The PreCompact
carry-forward text is Claude-only because only Claude Code has the hook.

`AgentEvent::ContextUsage` updates one atomic `meta.contextUsage` value in the
session document. Partial measurements preserve known fields; a zero capacity is
ignored. New non-resumed runs clear old usage. `meta.contextPeak` records the largest used-token count the session has reported and only rises, so a compaction does not hide that the chat crossed its limit; it is cleared with the usage, including when a resume comes back with a different session id. Post-turn updates can refresh the
snapshot without reopening a completed turn, and subagent events cannot change
the parent meter.

The existing document sync carries the value through the relay and local storage.
`WatchDocMessages` includes a typed `TranscriptUpdate` envelope with the snapshot,
including context-only commits and the opening reset. Old readers ignore the
additive field; old hosts decode as unavailable. Thin-document rebuilding also
preserves the snapshot. UI rendering reads the in-memory state, with no polling,
provider calls, filesystem access, or new remote endpoint.

Validation covers adapter normalization, compaction to zero, cache accounting,
subagent isolation, snapshot and incremental import, thin rebuilds, context-only
watch updates, reconnects, and old/new watch compatibility. Screenshots use the
native desktop attached to a viewing engine; a separate host sends deterministic
Claude protocol fixtures through a local relay. The measurements are test data.
