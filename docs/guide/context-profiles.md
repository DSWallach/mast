# Space context profiles

A Space can decide what instruction text its worker chats start with. Two files under `<space root>/.mast/` (an item's worktree copy wins over the Space root) hold the rules; no harness loads them by itself, so Mast compiles a slice per chat and delivers it the same way for every provider.

## The Context profiles section

The **Context profiles** section on the Space root page in the Work Outline shows each role's compiled slice with its token count, and edits the Space's `.mast/AGENTS.md` and `.mast/context.toml` in place. A save is atomic and is refused if the file changed on disk since it was loaded. Files that are oversize or not UTF-8 open read-only; symlinks and directories cannot be edited.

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

`budget_tokens` defaults to half the tier's packet cap (1,500 for Tier 1, 3,000 for Tiers 2 and 3). Over budget, Mast drops `low` sections, switches full variants to short ones, then drops `normal` sections. The packet layer order is fixed.

Mast’s own Space uses these files to keep worker instructions within the packet budget. Use the compiler diagnostics to check the delivered size when you change a section or add a role.

## Launch capabilities

The execution host reads launch preferences from the Space root's `.mast/context.toml` when it starts a harness process. Omitted launch fields preserve the harness defaults. An explicit `[profile.interactive]` table opts parentless chats into launch preferences.

```toml
[profile.worker]
capabilities = ["shell", "edit", "search", "mcp:mast-agent"]
servers = ["mast-agent"]
settings_sources = ["project", "local"]
memory_index = "off"
```

When both lists are present, a server must appear in `capabilities` as `mcp:<name>` and in `servers` as `mast-agent` or `user:<name>`. An empty list selects none. Unsupported settings log once per harness and setting. Launch preferences control what the adapter exposes. Existing approval rules and sandbox restrictions still apply.

| Harness | Mapping |
| --- | --- |
| Claude Code | Built-in tool allowlist, Chrome toggle, settings sources, auto memory and strict MCP configuration for Mast and selected user servers from the active Claude account. |
| Codex | Shell, cached web search, subagents, browser and memory config. Omitting `edit` from an explicit capability list selects the read-only sandbox. Repository search uses the shell. An explicit allowlist filters configured MCP servers by name and disables Codex Apps and plugins. |
| Cursor | SDK tool allowlist, project and user settings sources, and selection of the injected Mast server. |
| ACP | Selection of the injected Mast server. The agent controls its own built-in tools and settings. |

### Claude worker settings and auto memory

Autonomous Claude chats with a required report (workers) load only project and local settings and start with auto memory off. Reviewers and interactive chats keep Claude's ordinary defaults, so user agents and plugins stay available to them. To give workers user settings back, put this in the Space root's `.mast/settings.json`:

```json
{
  "claude": {
    "workerSettingSources": ["user", "project", "local"]
  }
}
```

A role's `settings_sources` and `memory_index` in `.mast/context.toml` take precedence over this setting. The usage ledger records the applied values under `diagnostics.category = 'claude_launch_settings'`.

## What the chat sees

The slice heads layer 3 of the worker packet, ahead of the memory rules. It ends with one line listing the headings left out for budget, tier or paths (not sections for other roles or excluded ones); read any of them with `context_read_slice {target: "agents:<heading>"}` (`agents` alone lists the headings). The line is left out when the chat cannot call `context_read_slice`, and always for the `title` role. The `artifact_get_plan` reply reports `profileTokens`, `profileDropped`, per-section bytes in `profileSections` and any parse problems in `profileDiagnostics`. Mast records those rows in the active turn’s `diagnostics` table under `context_profile`, with zero delivered bytes for any slice omitted from the packet. If the slice cannot fit under the packet cap it is left out whole, and the reply says `profileOverCap: true` with a note naming its sections; they stay readable with `context_read_slice`.

A worktree's `.mast/AGENTS.md` is trusted input: it is read from the checkout, so anyone who can commit to the branch can add text to the worker packet.
