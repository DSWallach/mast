#!/usr/bin/env python3
"""Replay Claude tool outputs locally. Stdout contains aggregate counts only."""

import argparse
from collections import Counter, defaultdict
from dataclasses import dataclass, field
import hashlib
import json
from pathlib import Path
import re
import shlex
import sqlite3


RULES = ("R1", "R2", "R3", "R4", "R5")
LINE_PREFIX = re.compile(r"^\s*\d+[\t→]")
DIFF_STAT = re.compile(r"^ ([^\n|]+?)\s+\|\s+[^\n]+$", re.M)
MAST_WINDOW = re.compile(r"^mcp__mast(?:[-_][a-zA-Z0-9_-]+)?__(read_chat|wait_for_turn)$")
ANCHOR_PATTERNS = {
    "path": r"(?<![\w/])(?:[~.]?/)?(?:[\w.@+-]+/)+[\w.@+-]+|\b[\w-]+\.(?:rs|py|md|toml|jsonl?|ya?ml|sh|tsx?|jsx?|sql|lock)\b",
    "symbol": r"\b(?:[A-Za-z_]\w*(?:::\w+)+|[a-z]\w*_[a-zA-Z0-9_]\w*|[A-Z][a-z0-9]+(?:[A-Z][a-z0-9]+)+|[a-z]+(?:[A-Z][a-z0-9]+)+)\b",
    "line_number": r"(?:\b(?:lines?|offset)\s+|\b[A-Za-z_./-]+\.[A-Za-z0-9]+:)(\d{1,7})\b",
    "error_code": r"\b(?:E\d{4}|[A-Z][A-Z_]{2,}_ERROR|HTTP\s+[45]\d\d|(?:exit(?:ed with)?(?: code)?|status)\s+[1-9]\d*)\b",
    "quoted_string": r"`([^`\n]{2,250})`|\"([^\"\n]{2,250})\"|'([^'\n]{2,250})'",
    "commit_id": r"\b(?=[0-9a-f]{7,40}\b)(?=[0-9a-f]*[0-9])[0-9a-f]*[a-f][0-9a-f]*\b",
}
ANCHORS = {name: re.compile(pattern, re.I if name == "line_number" else 0)
           for name, pattern in ANCHOR_PATTERNS.items()}


def jsonl(path, counters=None):
    with path.open("rb") as source:
        for line in source:
            try:
                row = json.loads(line)
            except (ValueError, UnicodeError):
                if counters is not None:
                    counters["invalid_records"] += 1
                continue
            if isinstance(row, dict):
                yield row


def compact_json(value):
    return json.dumps(value, ensure_ascii=False, separators=(",", ":"))


def size(text):
    return len(text.encode("utf-8", errors="replace"))


def payload(content):
    if isinstance(content, str):
        return content, True
    if isinstance(content, list):
        text_only = all(isinstance(b, dict) and b.get("type") == "text"
                        and isinstance(b.get("text"), str) for b in content)
        return "".join(b["text"] if isinstance(b, dict) and b.get("type") == "text"
                       and isinstance(b.get("text"), str) else compact_json(b)
                       for b in content), text_only
    return (compact_json(content), False) if content is not None else ("", False)


def worker_sessions(bundle, journals, usage_db):
    """Join M0 chat IDs to local native Claude sessions via journal events."""
    snapshot = json.loads((bundle / "snapshot.json").read_text())
    children = {row["id"]: row for row in snapshot["chats"]
                if row.get("parent_id") and row.get("harness") == "ClaudeCode"}
    workers, parent_matches = set(), set()
    with sqlite3.connect(usage_db.resolve().as_uri() + "?mode=ro&immutable=1", uri=True) as db:
        for chat, parent in db.execute("""
            SELECT DISTINCT chat, json_extract(context, '$.parentChatId')
            FROM turns WHERE json_extract(context, '$.agentType') = 'worker'
        """):
            if chat in children and isinstance(parent, str) and parent:
                workers.add(chat)
                if parent == children[chat]["parent_id"]:
                    parent_matches.add(chat)
    native_ids = set()
    linked = set()
    for root in journals:
        for chat in workers:
            path = root / (chat + ".jsonl")
            if not path.is_file() or path.is_symlink():
                continue
            for row in jsonl(path):
                event = row.get("event", {})
                if event.get("type") == "sessionStarted" and event.get("sessionId"):
                    native_ids.add(event["sessionId"])
                    linked.add(chat)
    return native_ids, {"bundle_child_chats": len(children), "role_confirmed_chats": len(workers),
                        "matching_parent_ids": len(parent_matches),
                        "journal_linked_chats": len(linked),
                        "linked_native_sessions": len(native_ids)}


@dataclass
class ToolEvent:
    """One paired result in the in-memory tool_events replay table."""
    name: str
    args: dict
    output: str
    textual: bool
    error: bool
    metadata: dict
    request_at_result: int
    next_response: list = field(default_factory=list)
    carry: int = 0
    sequence: int = 0


def replay_table(records, counts):
    """Yield one compact-delimited table at a time with request exposure and lookahead."""
    has_requests = any(row.get("type") == "api-request" for row in records)
    events, waiting, uses, seen_results = [], [], {}, set()
    requests, last_response = 0, None
    response = []
    for row in records:
        kind = row.get("type")
        if row.get("isCompactSummary") or (
            kind == "system" and row.get("subtype") == "compact_boundary"
        ):
            if events:
                for event in events:
                    event.carry = requests - event.request_at_result
                yield events
            events, waiting, uses = [], [], {}
            requests, last_response = 0, None
            continue
        msg = row.get("message")
        blocks = msg.get("content") if isinstance(msg, dict) else None
        if kind == "api-request":
            requests += 1
        if kind == "assistant" and isinstance(blocks, list) and not row.get("isApiErrorMessage"):
            key = msg.get("id") or row.get("requestId") or row.get("uuid")
            if last_response is None or key != last_response:
                if not has_requests:
                    requests += 1
                response = []
                last_response = key
            for event in waiting:
                event.next_response = response
            waiting.clear()
            for block in blocks:
                if block.get("type") == "text" and isinstance(block.get("text"), str):
                    response.append(block["text"])
                if block.get("type") == "tool_use" and isinstance(block.get("id"), str):
                    args = block.get("input")
                    args = args if isinstance(args, dict) else {}
                    uses[block["id"]] = (block.get("name", ""), args)
                    response.extend(strings(args))
        if kind == "user" and isinstance(blocks, list):
            if not any(b.get("type") == "tool_result" for b in blocks):
                if not row.get("isMeta"):
                    waiting.clear()
            for block in blocks:
                if block.get("type") != "tool_result":
                    continue
                tool_id = block.get("tool_use_id")
                if tool_id in seen_results:
                    counts["duplicate_results"] += 1
                    continue
                seen_results.add(tool_id)
                use = uses.pop(tool_id, None)
                if use is None:
                    counts["unpaired_results"] += 1
                    continue
                text, textual = payload(block.get("content"))
                metadata = row.get("toolUseResult")
                event = ToolEvent(*use, text, textual, bool(block.get("is_error")),
                                  metadata if isinstance(metadata, dict) else {}, requests,
                                  sequence=len(events) + 1)
                events.append(event)
                waiting.append(event)
    for event in events:
        event.carry = requests - event.request_at_result
    if events:
        yield events


def strings(value):
    if isinstance(value, str):
        yield value
    elif isinstance(value, dict):
        for key, item in value.items():
            if key in {"offset", "line", "line_number", "start_line", "end_line"} and type(item) is int:
                yield f"line {item}"
            else:
                yield from strings(item)
    elif isinstance(value, list):
        for item in value:
            yield from strings(item)


def shell_rule(command):
    """Accept one literal command. Do not execute input or infer revision/path ambiguity."""
    # Screen operators in unquoted text while preserving literal quoted patterns.
    shell_tokens = re.compile(r"""'[^']*'|"(?:\\.|[^"\\])*"|\\[^\n]|[\n\r;&|<>$`()]""")
    for match in shell_tokens.finditer(command):
        token = match[0]
        if len(token) == 1 or (token.startswith('"') and re.search(r'(?<!\\)[$`]', token)):
            return None
    try:
        argv = shlex.split(command)
    except ValueError:
        return None
    if not argv:
        return None
    if argv[:2] in (["git", "diff"], ["git", "show"]) and revision_only(argv[2:]):
        return "R2"
    if argv[0] in {"grep", "rg", "cat"} or (
        argv[0] == "sed" and len(argv) > 1 and argv[1] == "-n"
    ):
        return "R3"
    return None


def revision_only(args):
    """Recognize path-free forms using conservative, unambiguous revision syntax."""
    if args and args[-1] == "--":
        args = args[:-1]
    flags = {"--cached", "--staged", "--no-color", "--color=never", "--no-ext-diff",
             "--patch", "-p", "--stat", "--no-renames", "--find-renames", "--oneline"}
    revision = r"(?:HEAD|[0-9a-f]{7,40}|refs/[^.\s]+)(?:[~^]\d*)*"
    revision_range = rf"{revision}(?:\.{{2,3}}{revision})?"
    branch = r"[A-Za-z0-9_][A-Za-z0-9_./-]*(?:[~^]\d*)*"
    branch_range = rf"{branch}\.{{2,3}}{branch}"
    return all(arg in flags or re.fullmatch(revision_range, arg)
               or re.fullmatch(branch_range, arg) for arg in args)


def read_file(event):
    meta = event.metadata
    f = meta.get("file")
    if meta.get("type") != "text" or not isinstance(f, dict):
        return None
    content, count = f.get("content"), f.get("numLines")
    if not isinstance(content, str) or type(count) is not int:
        return None
    return f


def r2_rewrite(text):
    """Recover diff paths and line counts from the recorded patch, without running Git."""
    entries = []
    for part in re.split(r"(?m)^diff --git ", text)[1:]:
        header, _, patch = part.partition("\n")
        destination = re.search(r"(?m)^\+\+\+ b/(.+)$", patch)
        source = re.search(r"(?m)^--- a/(.+)$", patch)
        try:
            paths = shlex.split(header)
        except ValueError:
            paths = []
        path = destination or source
        name = path[1] if path else paths[1].removeprefix("b/") if len(paths) == 2 else ""
        if not name:
            return None
        hunks = re.split(r"(?m)^@@ .*?@@[^\n]*\n", patch)[1:]
        added = sum(len(re.findall(r"(?m)^\+", hunk)) for hunk in hunks)
        deleted = sum(len(re.findall(r"(?m)^-", hunk)) for hunk in hunks)
        binary = re.search(r"(?m)^(?:Binary files |GIT binary patch)", patch)
        entries.append(f" {name} | {'Bin' if binary else f'{added + deleted} (+{added}/-{deleted})'}")
    stat = DIFF_STAT.findall(text) if not entries else []
    if not entries and not stat:
        return None
    summary = "\n".join(entries or [m[0] for m in DIFF_STAT.finditer(text)])
    return summary + "\n" + text.encode(errors="replace")[:4000].decode(errors="ignore") + "\n[replay <id>]"


def r5_rewrite(event, method, chat_messages, wait_messages, message_bytes):
    """Window recorded MCP JSON, preserving status and other response fields."""
    if method == "read_chat" and (
        event.args.get("limit") is not None or event.args.get("offset", 0)
    ):
        return None
    try:
        obj = json.loads(event.output)
    except ValueError:
        return None
    if not isinstance(obj, dict):
        return None
    turn = obj.get("turn") if method == "wait_for_turn" else obj
    key = "replies" if method == "wait_for_turn" else "messages"
    if not isinstance(turn, dict) or not isinstance(turn.get(key), list):
        return None
    entries = turn[key]
    limit = wait_messages if key == "replies" else chat_messages
    kept = entries[-limit:]
    clipped = len(entries) - len(kept)
    shortened = False
    indent = re.search(r"\n( +)\"", event.output)

    def serialize(value):
        if indent:
            return json.dumps(value, ensure_ascii=False, indent=len(indent[1]))
        return compact_json(value)

    normalized_before = size(serialize(obj))
    for entry in kept:
        if isinstance(entry, dict) and isinstance(entry.get("text"), str):
            raw = entry["text"].encode(errors="replace")
            if len(raw) > message_bytes:
                suffix = raw[-message_bytes:].decode(errors="ignore")
                entry["text"] = suffix
                entry["textOmittedBytes"] = entry.get("textOmittedBytes", 0) + len(raw) - size(suffix)
                shortened = True
    if not clipped and not shortened:
        return None
    if key == "messages":
        turn["returned"] = len(kept)
        turn["olderRemaining"] = turn.get("olderRemaining", 0) + clipped
        turn["nextOffset"] = turn.get("newerSkipped", 0) + len(kept)
    turn[key] = kept
    turn["truncated"] = True
    turn["truncatedHint"] = "Use read_chat to retrieve earlier text."
    replacement = serialize(obj)
    return replacement, normalized_before - size(replacement)


def candidates(event, seen_reads, diagnostics, args):
    if event.error or not event.textual:
        return {}
    text = event.output
    before = size(text)
    replacements = {}
    r5_saved = 0
    if event.name == "Read":
        f = read_file(event)
        if f is None:
            diagnostics["read_without_text_metadata"] += 1
            return {}
        source_bytes = size(f["content"])
        complete = (f.get("startLine") in (0, 1) and f["numLines"] == f.get("totalLines")
                    and not event.metadata.get("truncatedByTokenCap"))
        path = event.args.get("file_path") or f.get("filePath")
        # A partial slice over the threshold already proves the file is large enough.
        if event.args.get("limit") is None and source_bytes > 20000:
            lines = text.splitlines(keepends=True)
            if len(lines) > 200 and all(LINE_PREFIX.match(line) for line in lines[:200]):
                qualifier = "" if complete else "at least "
                replacements["R1"] = ("".join(lines[:200])
                                      + f"\n[File {qualifier}{source_bytes} bytes. "
                                      "Use offset for later lines.]")
            else:
                diagnostics["r1_no_savings_or_unrecognized_rendering"] += 1
        if isinstance(path, str):
            digest = hashlib.sha256(f["content"].encode(errors="replace")).digest()
            observed = (f.get("mtimeNs", f.get("mtime")), f.get("size"))
            prior = seen_reads.get(path)
            same_slice = prior and prior[0] == (f.get("startLine"), digest)
            if prior:
                if None not in observed and prior[1] == observed and same_slice:
                    replacements["R4"] = (f"unchanged since turn {prior[2]}; use offset/limit "
                                          "or context_read_slice to re-read a part")
                elif same_slice:
                    diagnostics["r4_identical_without_matching_stat"] += 1
                    replacements["R4_proxy"] = (f"unchanged since turn {prior[2]}; use offset/limit "
                                                "or context_read_slice to re-read a part")
            seen_reads[path] = ((f.get("startLine"), digest), observed, event.sequence)
    if event.name == "Bash" and isinstance(event.args.get("command"), str):
        rule = shell_rule(event.args["command"])
        if rule == "R2" and before > 8000:
            output = r2_rewrite(text)
            if output:
                replacements["R2"] = output
            else:
                diagnostics["r2_unrecoverable_stat"] += 1
        if rule == "R3" and before > 12000:
            raw = text.encode(errors="replace")
            head = raw[:8000].decode(errors="ignore")
            tail = raw[-2000:].decode(errors="ignore")
            omitted = raw[size(head):before - size(tail)]
            replacements["R3"] = (head + f"\n[… {omitted.count(bytes([10]))} lines, "
                                  f"{len(omitted)} bytes dropped; replay <id>]\n" + tail)
    window = MAST_WINDOW.fullmatch(event.name)
    if window:
        diagnostics[f"r5_calls_{window[1]}"] += 1
        if window[1] == "read_chat" and (
            event.args.get("limit") is not None or event.args.get("offset", 0)
        ):
            diagnostics["r5_read_chat_explicit_window"] += 1
        rewrite = r5_rewrite(event, window[1], args.chat_messages, args.wait_messages,
                            args.message_bytes)
        if rewrite is not None:
            output, saved = rewrite
            if saved > 0:
                diagnostics[f"r5_changed_{window[1]}"] += 1
                replacements["R5"] = output
                r5_saved = saved
    measured = {}
    for rule, output in replacements.items():
        saved = r5_saved if rule == "R5" else before - size(output)
        if saved > 0:
            measured[rule] = (output, saved)
    return measured


DECLARATIONS = re.compile(
    r"\b(?:fn|def|class|struct|enum|trait|interface|function|const|let|type)\s+([A-Za-z_]\w*)"
)
SOURCE_LINES = re.compile(
    r"(?m)^\s*(\d{1,7})[\t→]|(?:\b[A-Za-z_./-]+\.[A-Za-z0-9]+):(\d{1,7})\b"
    r"|\b(?:lines?|offset)\s+(\d{1,7})\b", re.I
)


def anchor_set(parts, original=""):
    anchors = defaultdict(set)
    for part in parts:
        for name, expression in ANCHORS.items():
            for match in expression.finditer(part):
                value = next((v for v in match.groups() if v is not None), match[0])
                anchors[name].add(value)
        # Preserve plain identifiers explicitly cited in Markdown, without treating
        # common prose words that happen to occur in source as references.
        anchors["symbol"].update(re.findall(r"`([A-Za-z_]\w*)`", part))
    mentioned = set(re.findall(r"\b[A-Za-z_]\w*\b", "\n".join(parts)))
    anchors["symbol"].update(mentioned.intersection(DECLARATIONS.findall(original)))
    return anchors


def contains(text, value):
    if value.isalnum() or re.fullmatch(r"[\w:.@/+~-]+", value):
        return bool(re.search(r"(?<![\w])" + re.escape(value) + r"(?![\w])", text))
    return value in text


def score(anchors, original, replacement, result):
    for name, values in anchors.items():
        if name == "line_number":
            def references(text):
                return {next(v for v in match.groups() if v is not None)
                        for match in SOURCE_LINES.finditer(text)}

            before_lines, after_lines = references(original), references(replacement)
            result["anchors_line_number"] += len(values & before_lines)
            result["lost_line_number"] += len((values & before_lines) - after_lines)
            continue
        for value in values:
            if contains(original, value):
                result["anchors_" + name] += 1
                if not contains(replacement, value):
                    result["lost_" + name] += 1


def measure(tables, args, aggregate):
    counts, rules = aggregate["counts"], aggregate["rules"]
    for table in tables:
        seen_reads = {}
        read_paths = set()
        for event in table:
            before = size(event.output)
            counts["results"] += 1
            counts["raw_bytes"] += before
            counts["carried_bytes"] += before * event.carry
            counts["errors"] += event.error
            path = event.args.get("file_path") if event.name == "Read" else None
            if isinstance(path, str):
                if path in read_paths:
                    counts["same_path_repeats"] += 1
                    counts["same_path_repeat_carried_upper_bound"] += before * event.carry
                read_paths.add(path)
            proposals = candidates(event, seen_reads, counts, args)
            if not proposals:
                continue
            anchors = anchor_set(event.next_response, event.output)
            for rule, (replacement, saved) in proposals.items():
                metric = rules[rule]
                metric["changed"] += 1
                metric["raw_saved"] += saved
                metric["carried_saved"] += saved * event.carry
                metric["no_next_response"] += not event.next_response
                score(anchors, event.output, replacement, metric)
            # Currently R1/R4 are the only possible overlap, and the exact R4
            # rule takes precedence when both are eligible.
            selected = [r for r in RULES if r in proposals]
            if selected:
                mask = "+".join(selected)
                for rule in selected:
                    aggregate["pack_masks"][mask][rule] += proposals[rule][1] * event.carry


def verdict(counts, rules, masks):
    denominator = counts["carried_bytes"]
    results, passing = {}, set()
    for rule in (*RULES, "R4_proxy"):
        row = rules[rule]
        anchors = sum(n for key, n in row.items() if key.startswith("anchors_"))
        lost = sum(n for key, n in row.items() if key.startswith("lost_"))
        required = 995 if rule in {"R1", "R4", "R4_proxy"} else 980
        saved = row["carried_saved"]
        survival = 100 * (anchors - lost) / anchors if anchors else None
        savings = 100 * saved / denominator if denominator else None
        passes = (rule in RULES and anchors > 0 and denominator > 0
                  and 1000 * (anchors - lost) >= required * anchors
                  and 100 * saved >= 3 * denominator)
        if passes:
            passing.add(rule)
        results[rule] = {"anchors": anchors, "lost": lost, "survival_pct": survival,
                         "carried_reduction_pct": savings, "passes": passes}

    def pack_saved(allowed):
        savings = 0
        for mask, per_rule in masks.items():
            eligible = allowed.intersection(mask.split("+"))
            for rule in ("R4", "R1", "R2", "R3", "R5"):
                if rule in eligible:
                    savings += per_rule[rule]
                    break
        return savings

    kept = pack_saved(passing)
    return {"rules": results, "kept_rules": sorted(passing), "kept_carried_saved": kept,
            "all_candidate_carried_saved": pack_saved(set(RULES)),
            "pack_passes": denominator > 0 and 10 * kept >= denominator}


def merge_reports(paths):
    reports = [json.loads(path.read_text()) for path in paths]
    windows = reports[0]["windows"]
    if any(report["windows"] != windows for report in reports):
        raise ValueError("reports use different R5 windows")
    counts = Counter()
    rules = {rule: Counter() for rule in (*RULES, "R4_proxy")}
    masks = defaultdict(Counter)
    for report in reports:
        scope = report["scopes"]["role_confirmed_children"]
        counts.update(scope["counts"])
        for rule, row in scope["rules"].items():
            rules[rule].update(row)
        for mask, saved in scope["pack_masks"].items():
            masks[mask].update(saved)
    return {"counts": counts, "rules": rules, "windows": windows,
            "verdict": verdict(counts, rules, masks)}



def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--claude-dir", type=Path)
    parser.add_argument("--bundle", type=Path)
    parser.add_argument("--usage-db", type=Path)
    parser.add_argument("--journals", type=Path, action="append")
    parser.add_argument("--project-filter", default="Work-mast")
    parser.add_argument("--chat-messages", type=int, default=10)
    parser.add_argument("--wait-messages", type=int, default=1)
    parser.add_argument("--message-bytes", type=int, default=4000)
    parser.add_argument("--merge", type=Path, nargs="+",
                        help="merge the child-worker aggregates from prior host runs")
    args = parser.parse_args()
    if args.merge:
        if args.claude_dir or args.bundle or args.journals or args.usage_db:
            parser.error("--merge takes only prior aggregate reports")
        print(json.dumps(merge_reports(args.merge), sort_keys=True, indent=2))
        return
    if not (args.claude_dir and args.bundle and args.journals and args.usage_db):
        parser.error("supply --claude-dir, --bundle, --journals and --usage-db, or use --merge")
    if min(args.chat_messages, args.wait_messages, args.message_bytes) < 1:
        parser.error("window sizes must be positive")
    for root in (args.claude_dir, args.bundle, *args.journals):
        if not root.is_dir():
            parser.error("all input directories must exist")
    workers, join = worker_sessions(args.bundle, args.journals, args.usage_db)
    scopes = {label: {"counts": Counter(), "rules": {r: Counter() for r in (*RULES, "R4_proxy")},
                      "pack_masks": defaultdict(Counter)}
              for label in ("role_confirmed_children", "other_or_unmapped")}
    for path in sorted(args.claude_dir.rglob("*.jsonl")):
        project = path.relative_to(args.claude_dir).parts[0]
        if (args.project_filter not in project or path.is_symlink()
                or not path.is_file()):
            continue
        scope = scopes["role_confirmed_children" if path.stem in workers else "other_or_unmapped"]
        scope["counts"]["transcripts"] += 1
        records = list(jsonl(path, scope["counts"]))
        scope["counts"]["fallback_transcripts"] += not any(
            row.get("type") == "api-request" for row in records)
        scope["counts"]["compact_markers"] += sum(
            bool(row.get("isCompactSummary") or
                 (row.get("type") == "system" and row.get("subtype") == "compact_boundary"))
            for row in records)
        measure(replay_table(records, scope["counts"]), args, scope)
    for scope in scopes.values():
        scope["verdict"] = verdict(scope["counts"], scope["rules"], scope["pack_masks"])
    print(json.dumps({"join": join, "scopes": scopes,
                      "windows": [args.chat_messages, args.wait_messages, args.message_bytes]},
                     sort_keys=True, indent=2))


if __name__ == "__main__":
    main()
