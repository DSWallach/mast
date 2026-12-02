# Space context profiles

A Space can decide what instruction text its worker chats start with. Two files under `<space root>/.mast/` (an item's worktree copy wins over the Space root) hold the rules; no harness loads them by itself, so Mast compiles a slice per chat and delivers it the same way for every provider.

## `.mast/AGENTS.md`

Plain Markdown. Each `#` or `##` heading starts a section. An optional tag line directly under the heading narrows it:

```
## Git, Branches, and Commits
<!-- mast: roles=worker,coordinator tiers=1 priority=high variant=short paths=crates/core/** -->
```

| Key | Values | Default |
| --- | --- | --- |
| `roles` | `worker`, `verifier`, `reviewer`, `coordinator`, `lead`, `manager`, `title`, `interactive`, `all` | `all` |
| `tiers` | `1`, `2`, `3`, `all` | `all` |
| `priority` | `high`, `normal`, `low` (`low` goes first when over budget; `high` is never dropped) | `normal` |
| `variant` | `short`, `full`: a heading may appear twice, once per variant | none |
| `paths` | globs; kept only when the item's owned paths intersect | none |

Unknown keys and values are ignored and reported as diagnostics; they never fail a launch. A worktree's file is layered over the Space root's (the item's worktree first), and a worktree section replaces the Space root's section with the same heading and variant.

## `.mast/context.toml`

```toml
[profile.default]
budget_tokens = 2000

[profile.worker]
variant = "auto"            # short for tier 1, full otherwise; or "short" / "full"
[profile.worker.sections]
exclude = ["Crate Map", "tag:priority=low"]

[profile.interactive]
deliver = true              # interactive chats get nothing unless the Space opts in
```

`budget_tokens` defaults to half the tier's packet cap (1,500 for Tier 1, 3,000 for Tiers 2 and 3). Over budget, Mast drops `low` sections, switches full variants to short ones, then drops `normal` sections. `capabilities`, `servers`, `settings_sources`, `memory_index` and `layers` are carried for the harness adapters (W10-B) and do not affect the slice.

## What the chat sees

The slice heads layer 3 of the worker packet, ahead of the memory rules. It ends with one line listing the headings left out for budget, tier or paths (not sections for other roles or excluded ones); read any of them with `context_read_slice {target: "agents:<heading>"}` (`agents` alone lists the headings). The line is left out when the chat cannot call `context_read_slice`, and always for the `title` role. The `artifact_get_plan` reply reports `profileTokens`, `profileDropped`, per-section bytes in `profileSections` (the `context_profile` diagnostics rows) and any parse problems in `profileDiagnostics`. If the slice cannot fit under the packet cap it is left out whole, and the reply says `profileOverCap: true` with a note naming its sections; they stay readable with `context_read_slice`.

A worktree's `.mast/AGENTS.md` is trusted input: it is read from the checkout, so anyone who can commit to the branch can add text to the worker packet.
