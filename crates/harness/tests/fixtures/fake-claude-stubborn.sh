#!/bin/sh
# Stubborn fake Claude Code CLI for the hand-off termination tests.
#
# Reads the first stream-json user line, takes `file=<path>` from the prompt,
# and then behaves like a turn that will not stop: it ignores INT and TERM,
# reports a running Bash tool call that never finishes, and keeps appending to
# the file from this process and from a descendant in the same process group.
# Only a SIGKILL of the group ends it, which is the harness's last escalation.
# It writes its pid (the group leader's) to `<path>.pid` so a test can fence the
# group itself. Driven by crates/engine/tests/work_outline_launch.rs; no
# provider account is involved.

# The harness probes `--help` for the Work Outline instruction flags before it
# launches with instructions.
if [ "$1" = "--help" ]; then
    printf '%s\n' '  --append-system-prompt-file <path>  Append a system prompt from a file' \
        '  --system-prompt-snapshot <on|off>  Record the system prompt'
    exit 0
fi
if [ "$1" = "--version" ]; then
    printf '%s\n' '2.1.332 (Claude Code)'
    exit 0
fi

read -r first || exit 1

file=$(printf '%s\n' "$first" | sed 's/.*file=\([^ "\\]*\).*/\1/')
[ -n "$file" ] || exit 1

# Ignored signals are inherited, so the descendant ignores them too.
trap '' INT TERM

printf '%s\n' "$$" > "$file.pid"
printf '%s\n' '{"type":"system","subtype":"init","model":"claude-fable-5","tools":["Bash"],"cwd":"/tmp","session_id":"sess-stubborn"}'
printf '%s\n' '{"type":"assistant","message":{"content":[{"type":"tool_use","id":"toolu_stubborn","name":"Bash","input":{"command":"write forever"}}]}}'

( while :; do printf 'child\n' >> "$file"; sleep 0.05; done ) &
while :; do printf 'main\n' >> "$file"; sleep 0.05; done
