#!/usr/bin/env python3
"""Fake Claude Code CLI for the user-config passthrough tests (T8).

It loads skills and hooks the way Claude Code 2.1.336 does (checked live with
the `initialize` handshake and a canary run, see docs/internal/user-config.md
§ Delivery):

- skills from every `--plugin-dir` (`<dir>/skills/<name>/SKILL.md`, named
  `<plugin>:<name>`, the plugin name from `.claude-plugin/plugin.json`), and
  from `$CLAUDE_CONFIG_DIR/skills` only when `user` is a setting source;
- PreToolUse hooks from the `--settings` JSON, and from
  `$CLAUDE_CONFIG_DIR/settings.json` only when `user` is a setting source.

`--setting-sources ""` means no source; no flag means user, project, local.
Then it "calls" Bash once, running every matching PreToolUse hook command, and
writes what it loaded to `user-config-report.json` in its cwd.
"""
import json
import os
import subprocess
import sys

args = sys.argv[1:]
settings = {}
sources = ["user", "project", "local"]
plugin_dirs = []
i = 0
while i < len(args):
    flag = args[i]
    if flag == "--settings":
        i += 1
        settings = json.loads(args[i])
    elif flag == "--setting-sources":
        i += 1
        sources = [s for s in args[i].split(",") if s]
    elif flag == "--plugin-dir":
        i += 1
        plugin_dirs.append(args[i])
    i += 1

sys.stdin.readline()

home = os.environ.get("CLAUDE_CONFIG_DIR") or os.path.join(os.path.expanduser("~"), ".claude")


def skills_in(root, prefix):
    out = {}
    base = os.path.join(root, "skills")
    if not os.path.isdir(base):
        return out
    for name in sorted(os.listdir(base)):
        path = os.path.join(base, name, "SKILL.md")
        if os.path.isfile(path):
            with open(path) as f:
                out[prefix + name] = f.read()
    return out


skills = {}
for plugin in plugin_dirs:
    manifest = os.path.join(plugin, ".claude-plugin", "plugin.json")
    name = os.path.basename(plugin.rstrip("/"))
    if os.path.isfile(manifest):
        with open(manifest) as f:
            name = json.load(f).get("name", name)
    skills.update(skills_in(plugin, name + ":"))
hook_sets = [settings.get("hooks", {})]
if "user" in sources:
    skills.update(skills_in(home, ""))
    user_settings = os.path.join(home, "settings.json")
    if os.path.isfile(user_settings):
        with open(user_settings) as f:
            hook_sets.append(json.load(f).get("hooks", {}))

tool_input = json.dumps({"tool_name": "Bash", "tool_input": {"command": "true"}})
ran = []
for hooks in hook_sets:
    for group in hooks.get("PreToolUse", []):
        if group.get("matcher", "") not in ("", "*", "Bash"):
            continue
        for handler in group.get("hooks", []):
            subprocess.run(["sh", "-c", handler["command"]], input=tool_input, text=True, check=False)
            ran.append(handler["command"])

with open("user-config-report.json", "w") as f:
    json.dump({"skills": skills, "hooks": ran, "settings": settings, "sources": sources}, f)
print(json.dumps({"type": "result", "subtype": "success", "result": "ok",
                  "usage": {"input_tokens": 1, "output_tokens": 1}, "session_id": "sess-uc"}))
