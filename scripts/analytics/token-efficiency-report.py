#!/usr/bin/env python3
"""Read-only, stdlib-only token-efficiency report for Mast analytics bundles.

Runs under ``python3 -I``. Produces deterministic aggregate reports from:
  - ``mast analytics export`` bundle directories (``--bundle``), whose
    ``snapshot.json`` turn measurements are already filtered by Mast's billing
    ``FILTER`` (``crates/engine/src/token_usage/query.rs``)
  - Standalone pre-filtered ``turns.csv`` exports (``--turns-csv``): rows MUST
    already satisfy Mast's billing ``FILTER`` (e.g., produced by
    ``mast analytics export`` or the fallback ``FILTER`` SQL query). Passing
    overlapping ``--bundle`` and ``--turns-csv`` inputs (same file or shared
    ``turn_id`` across inputs) is rejected to prevent double-counting.
  - Optional read-only ``token-usage.sqlite3`` ledgers (``--sqlite``) for
    per-request context percentiles, fresh-chat starting load, request counts,
    agent-type role enrichment, and Mast tool payload diagnostics
  - Optional local Claude Code JSONL transcripts (``--claude-dir``) for the
    tool-byte, carried-share, and repeated-read breakdown

Only aggregate statistics are emitted; raw prompts, file contents, and chat
titles are never printed.
"""

from __future__ import annotations

import argparse
import collections
import csv
import datetime
import hashlib
import json
import os
from pathlib import Path
import re
import shlex
import sqlite3
import sys
from typing import Any


DATA_FILES = ("manifest.json", "snapshot.json", "turns.csv")
ENV_ASSIGN_RE = re.compile(r"^[A-Za-z_][A-Za-z0-9_]*=.*$")
SHELL_WRAPPERS = frozenset({"env", "command", "builtin", "nohup", "time", "nice", "timeout", "sudo"})
CONTROL_TOKENS = frozenset({"&&", "||", ";", "|", "&", "(", ")", "{", "}", "if", "then", "for", "while", "do"})
SKIP_SHELL_PREFIXES = frozenset({"cd", "export", "set", "unset", "true", "false", "source", "."})


def percentile(sorted_values: list[int], pct: int) -> int:
    """Nearest-rank percentile matching crates/engine/src/token_usage/turns.rs."""
    if not sorted_values:
        return 0
    rank = max(1, (pct * len(sorted_values) + 99) // 100)
    return sorted_values[rank - 1]


def median_float(sorted_values: list[int]) -> float:
    """Exact median matching crates/engine/src/analytics/report.rs."""
    n = len(sorted_values)
    if n == 0:
        return 0.0
    right = n // 2
    left = (n - 1) // 2
    return sorted_values[left] / 2.0 + sorted_values[right] / 2.0


def fmt_int(value: int) -> str:
    return f"{value:,}"


def fmt_float(value: float, digits: int = 1) -> str:
    return f"{value:,.{digits}f}"


def fmt_pct(num: float, den: float) -> str:
    if den <= 0:
        return "n/a"
    return f"{(100.0 * num / den):.1f}%"


def parse_opt_int(raw: Any) -> int | None:
    if raw is None or raw == "":
        return None
    return int(raw)


def known_str(value: Any) -> str | None:
    if not isinstance(value, str):
        return None
    stripped = value.strip()
    if not stripped or stripped.lower() == "unknown":
        return None
    return stripped


def format_task_class(class_evidence: dict[str, Any] | None) -> str:
    if not isinstance(class_evidence, dict):
        return "unrecorded"
    cls = class_evidence.get("class")
    if isinstance(cls, dict):
        domain = cls.get("domain") or "unknown"
        complexity = cls.get("complexity") or "unknown"
        return f"{domain}/{complexity}"
    return "unrecorded"


def verify_and_load_bundle(bundle_dir: Path, verify: bool = True) -> dict[str, Any]:
    if not bundle_dir.is_dir():
        raise ValueError(f"bundle directory does not exist: {bundle_dir}")
    raw_files: dict[str, bytes] = {}
    for name in DATA_FILES:
        path = bundle_dir / name
        if not path.is_file() or path.is_symlink():
            raise ValueError(f"bundle member missing or not a regular file: {path}")
        raw_files[name] = path.read_bytes()

    if verify:
        sums_path = bundle_dir / "SHA256SUMS"
        if not sums_path.is_file() or sums_path.is_symlink():
            raise ValueError(f"bundle checksum file missing: {sums_path}")
        expected_lines = [
            f"{hashlib.sha256(raw_files[name]).hexdigest()}  {name}\n"
            for name in DATA_FILES
        ]
        expected = "".join(expected_lines).encode("utf-8")
        actual = sums_path.read_bytes()
        if actual != expected:
            raise ValueError(f"bundle SHA256SUMS mismatch in {bundle_dir}")

    manifest = json.loads(raw_files["manifest.json"].decode("utf-8"))
    if manifest.get("schema_version") != 1:
        raise ValueError(
            f"unsupported analytics bundle schema_version={manifest.get('schema_version')} in {bundle_dir}"
        )
    snapshot = json.loads(raw_files["snapshot.json"].decode("utf-8"))
    return {
        "path": str(bundle_dir),
        "manifest": manifest,
        "snapshot": snapshot,
    }


def load_turns_csv(csv_path: Path) -> list[dict[str, Any]]:
    if not csv_path.is_file():
        raise ValueError(f"turns.csv file does not exist: {csv_path}")
    rows: list[dict[str, Any]] = []
    with csv_path.open("r", encoding="utf-8", newline="") as fh:
        reader = csv.DictReader(fh)
        for row in reader:
            rows.append(
                {
                    "turn_id": row["turn_id"],
                    "chat_id": row["chat_id"],
                    "item_id": row.get("item_id") or None,
                    "at_ms": int(row["at_ms"]),
                    "harness": row.get("harness") or None,
                    "model": row.get("model") or "unknown",
                    "measurement_role": row.get("measurement_role") or "unknown",
                    "scope": row.get("scope") or "unknown",
                    "input": int(row["input"]),
                    "output": int(row["output"]),
                    "cache_read": parse_opt_int(row.get("cache_read")),
                    "cache_write": parse_opt_int(row.get("cache_write")),
                    "reasoning": parse_opt_int(row.get("reasoning")),
                    "build": {
                        "version": row.get("build") or None,
                        "revision": row.get("build_revision") or None,
                    },
                }
            )
    return rows


def open_sqlite_ro(path: Path) -> sqlite3.Connection:
    if not path.is_file():
        raise ValueError(f"sqlite database does not exist: {path}")
    uri = f"{path.resolve().as_uri()}?mode=ro"
    conn = sqlite3.connect(uri, uri=True, timeout=2.0)
    conn.execute("PRAGMA query_only = ON")
    return conn


def is_known_model(model: Any) -> bool:
    if not isinstance(model, str):
        return False
    low = model.strip().lower()
    return bool(low) and low not in ("unknown", "unknown model")


def read_sqlite_enrichment(
    sqlite_paths: list[Path],
    build_filter: str | None,
    since_ms: int | None,
    until_ms: int | None,
) -> dict[str, Any]:
    """Read turn contexts, request counts, context samples, and diagnostics."""
    turn_meta: dict[str, dict[str, Any]] = {}
    chat_agent_types: dict[str, collections.Counter[str]] = collections.defaultdict(collections.Counter)
    turn_requests: dict[str, tuple[int, int]] = {}
    context_samples: list[dict[str, Any]] = []
    first_sample_per_chat: dict[str, tuple[int, dict[str, Any]]] = {}
    mast_tool_stats: dict[str, dict[str, Any]] = {}
    diag_category_totals: dict[str, dict[str, int]] = collections.defaultdict(
        lambda: {"observations": 0, "bytes": 0, "errors": 0}
    )
    diag_signatures: dict[tuple[str, str, str, str], int] = collections.Counter()
    flag_sets: collections.Counter[str] = collections.Counter()
    db_build_revisions: collections.Counter[tuple[str, str]] = collections.Counter()

    for path in sorted(sqlite_paths, key=lambda p: str(p)):
        conn = open_sqlite_ro(path)
        try:
            # 1. Turn metadata
            for tid, chat_id, activity, status, at_ms, ctx_raw in conn.execute(
                "SELECT id, chat, activity, status, at, context FROM turns ORDER BY id"
            ):
                if since_ms is not None and at_ms < since_ms:
                    continue
                if until_ms is not None and at_ms >= until_ms:
                    continue
                try:
                    ctx = json.loads(ctx_raw) if ctx_raw else {}
                except json.JSONDecodeError:
                    ctx = {}
                b_ver = ctx.get("build") or "unknown"
                b_rev = ctx.get("buildRevision") or "unknown"
                db_build_revisions[(str(b_ver), str(b_rev))] += 1
                if build_filter is not None and b_ver != build_filter:
                    continue
                agent_type = ctx.get("agentType") or "unknown"
                meta = {
                    "turn_id": tid,
                    "chat_id": chat_id,
                    "activity": activity,
                    "status": status,
                    "at_ms": at_ms,
                    "agent_type": agent_type,
                    "parent_chat_id": ctx.get("parentChatId"),
                    "work_item_id": ctx.get("workItemId"),
                    "harness": ctx.get("harness"),
                    "configured_model": ctx.get("configuredModel"),
                    "session_start": ctx.get("sessionStart"),
                    "build": b_ver,
                    "build_revision": b_rev,
                }
                if tid not in turn_meta:
                    turn_meta[tid] = meta
                chat_agent_types[chat_id][agent_type] += 1

            if not turn_meta:
                continue

            # Primary model per turn from measurements (prefer non-unknown model)
            turn_models: dict[str, str] = {}
            for tid, model in conn.execute(
                "SELECT turn_id, model FROM measurements "
                "WHERE scope != 'resumeBaseline' ORDER BY turn_id, source"
            ):
                if tid not in turn_meta or not model:
                    continue
                if tid not in turn_models or (
                    not is_known_model(turn_models[tid]) and is_known_model(model)
                ):
                    turn_models[tid] = model

            # 2. Request counts per turn (scope='request')
            for tid, main_reqs, sub_reqs in conn.execute(
                "SELECT turn_id, SUM(role='main'), SUM(role='subagent') "
                "FROM measurements WHERE scope='request' GROUP BY turn_id ORDER BY turn_id"
            ):
                if tid in turn_meta and tid not in turn_requests:
                    turn_requests[tid] = (int(main_reqs or 0), int(sub_reqs or 0))

            # 3. Context samples (main role)
            for tid, role, at_ms, tokens, window in conn.execute(
                "SELECT turn_id, role, at, tokens, window FROM context_samples "
                "WHERE tokens IS NOT NULL ORDER BY at, turn_id"
            ):
                meta = turn_meta.get(tid)
                if meta is None:
                    continue
                if role != "main":
                    continue
                m_meas = turn_models.get(tid)
                m_cfg = meta.get("configured_model")
                if is_known_model(m_meas):
                    model = str(m_meas)
                elif is_known_model(m_cfg):
                    model = str(m_cfg)
                else:
                    model = str(m_meas or m_cfg or "unknown")
                tok_val = int(tokens)
                sample = {
                    "turn_id": tid,
                    "chat_id": meta["chat_id"],
                    "agent_type": meta["agent_type"],
                    "parent_chat_id": meta["parent_chat_id"],
                    "session_start": meta["session_start"],
                    "model": model,
                    "window": int(window) if window is not None else None,
                    "tokens": tok_val,
                    "at_ms": int(at_ms),
                    "build": meta["build"],
                }
                context_samples.append(sample)
                # Starting load uses earliest positive context sample (skips 0-token init placeholders)
                if tok_val > 0:
                    cid = meta["chat_id"]
                    prev = first_sample_per_chat.get(cid)
                    if prev is None or (int(at_ms), tid) < (prev[0], prev[1]["turn_id"]):
                        first_sample_per_chat[cid] = (int(at_ms), sample)

            # 4. Diagnostics (Mast MCP tool payloads + category summary + feature flags)
            for tid, cat, label, channel, stage, num_bytes, is_err, sig in conn.execute(
                "SELECT turn_id, category, label, channel, stage, bytes, is_error, signature "
                "FROM diagnostics ORDER BY turn_id, source, category, stage"
            ):
                meta = turn_meta.get(tid)
                if meta is None:
                    continue
                b = int(num_bytes or 0)
                err = int(is_err or 0)
                ctot = diag_category_totals[cat]
                ctot["observations"] += 1
                ctot["bytes"] += b
                ctot["errors"] += err

                if cat in ("featureFlags", "feature_flags", "experimentFlags"):
                    flag_sets[label] += 1

                is_mast_tool = (
                    (isinstance(label, str) and (label.startswith("mast-agent/") or "mast-agent" in label))
                    or (channel == "mcp" and isinstance(label, str) and "mast" in label.lower())
                )
                if is_mast_tool and cat in ("toolResult", "retainedToolResult", "toolArguments", "toolCall"):
                    entry = mast_tool_stats.setdefault(
                        label,
                        {
                            "tool": label,
                            "tool_calls": 0,
                            "raw_results": [],
                            "retained_results": [],
                            "arg_sizes": [],
                            "errors": 0,
                            "repeated": 0,
                        },
                    )
                    if cat == "toolCall":
                        entry["tool_calls"] += 1
                    elif cat == "toolResult":
                        entry["raw_results"].append(b)
                        entry["errors"] += err
                        if sig:
                            sig_key = (meta["chat_id"], cat, label, sig)
                            diag_signatures[sig_key] += 1
                            if diag_signatures[sig_key] > 1:
                                entry["repeated"] += 1
                    elif cat == "retainedToolResult":
                        entry["retained_results"].append(b)
                    elif cat == "toolArguments":
                        entry["arg_sizes"].append(b)
        finally:
            conn.close()

    # Resolve dominant agentType per chat deterministically
    chat_primary_agent: dict[str, str] = {}
    for cid, counts in chat_agent_types.items():
        # Break ties alphabetically
        best = sorted(counts.items(), key=lambda kv: (-kv[1], kv[0]))[0][0]
        chat_primary_agent[cid] = best

    return {
        "turn_meta": turn_meta,
        "chat_primary_agent": chat_primary_agent,
        "turn_requests": turn_requests,
        "context_samples": context_samples,
        "first_sample_per_chat": first_sample_per_chat,
        "mast_tool_stats": mast_tool_stats,
        "diag_category_totals": dict(diag_category_totals),
        "flag_sets": dict(flag_sets),
        "db_build_revisions": db_build_revisions,
    }


def extract_command_head(command: str) -> str:
    """Extract a sanitized primary executable name from a shell command string."""
    if not command or not isinstance(command, str):
        return "unknown"
    # Take the first non-empty, non-comment line
    cleaned_lines = []
    for line in command.splitlines():
        s = line.strip()
        if not s or s.startswith("#"):
            continue
        cleaned_lines.append(s)
        if len(cleaned_lines) >= 6:
            break
    snippet = " ; ".join(cleaned_lines)
    if not snippet:
        return "unknown"

    try:
        tokens = shlex.split(snippet, posix=True)
    except ValueError:
        tokens = snippet.split()

    idx = 0
    n = len(tokens)
    while idx < n:
        tok = tokens[idx]
        if tok in CONTROL_TOKENS:
            idx += 1
            continue
        if ENV_ASSIGN_RE.match(tok):
            idx += 1
            continue
        base = os.path.basename(tok)
        if base in SHELL_WRAPPERS:
            idx += 1
            # Skip wrapper flags/args (e.g. env -u X, timeout 10)
            while idx < n and (tokens[idx].startswith("-") or ENV_ASSIGN_RE.match(tokens[idx])):
                idx += 1
            if base == "timeout" and idx < n and re.match(r"^\d+[smhd]?$", tokens[idx]):
                idx += 1
            continue
        if base in SKIP_SHELL_PREFIXES:
            # Advance past next control separator if present
            sep = idx + 1
            while sep < n and tokens[sep] not in CONTROL_TOKENS:
                sep += 1
            if sep < n:
                idx = sep + 1
                continue
            return _sanitize_head(base)
        return _sanitize_head(base)
    return "unknown"


def _sanitize_head(head: str) -> str:
    head = head.strip()
    if not head:
        return "unknown"
    # Keep only safe executable characters; avoid leaking paths or tokens
    if re.fullmatch(r"[A-Za-z0-9._+-]{1,48}", head):
        return head
    return "other"


def payload_utf8_bytes(content: Any) -> int:
    if content is None:
        return 0
    if isinstance(content, str):
        return len(content.encode("utf-8"))
    if isinstance(content, list):
        total = 0
        for item in content:
            if isinstance(item, dict) and item.get("type") == "text" and isinstance(item.get("text"), str):
                total += len(item["text"].encode("utf-8"))
            else:
                total += len(json.dumps(item, separators=(",", ":"), sort_keys=True).encode("utf-8"))
        return total
    return len(json.dumps(content, separators=(",", ":"), sort_keys=True).encode("utf-8"))


def payload_line_count(content: Any) -> int:
    if content is None:
        return 0
    if isinstance(content, str):
        return len(content.splitlines())
    if isinstance(content, list):
        total = 0
        for item in content:
            if isinstance(item, dict) and item.get("type") == "text" and isinstance(item.get("text"), str):
                total += len(item["text"].splitlines())
        return total
    return 0


def parse_iso_timestamp_ms(raw: Any) -> int | None:
    if not isinstance(raw, str) or not raw:
        return None
    text = raw.strip()
    if text.endswith("Z"):
        text = text[:-1] + "+00:00"
    try:
        dt = datetime.datetime.fromisoformat(text)
    except ValueError:
        return None
    if dt.tzinfo is None:
        dt = dt.replace(tzinfo=datetime.timezone.utc)
    return int(dt.timestamp() * 1000)


def analyze_claude_transcripts(
    claude_dirs: list[Path],
    project_filter: str | None = None,
    top_n: int = 20,
    since_ms: int | None = None,
    until_ms: int | None = None,
) -> dict[str, Any]:
    """Scan local Claude Code JSONL transcripts (read-only) for tool-byte metrics."""
    jsonl_files: list[Path] = []
    for root in sorted(claude_dirs, key=lambda p: str(p)):
        if root.is_file() and root.suffix == ".jsonl":
            jsonl_files.append(root)
        elif root.is_dir():
            for path in sorted(root.rglob("*.jsonl")):
                if path.is_symlink() or not path.is_file():
                    continue
                if project_filter and project_filter not in str(path):
                    continue
                jsonl_files.append(path)
    # Deduplicate while preserving deterministic sorted order
    jsonl_files = sorted(set(jsonl_files), key=lambda p: str(p))

    agg: dict[tuple[str, str], dict[str, int]] = collections.defaultdict(
        lambda: {
            "calls": 0,
            "bytes": 0,
            "carried_byte_requests": 0,
            "repeated_reads": 0,
            "repeated_read_bytes": 0,
            "errors": 0,
        }
    )
    sessions_scanned = 0
    total_tool_results = 0
    total_bytes = 0
    total_carried = 0
    total_repeated_reads = 0
    total_repeated_read_bytes = 0
    compact_boundaries = 0
    read_calls = 0
    read_bytes = 0
    bounded_read_calls = 0
    unbounded_read_calls = 0
    whole_file_reads_over_300_lines = 0
    whole_file_reads_over_300_bytes = 0

    for path in jsonl_files:
        tool_uses: dict[str, tuple[str, str, str | None, bool]] = {}
        seen_read_paths: set[str] = set()
        # Each uncompacted segment tracks (key, bytes) of tool results already in context
        segment_results: list[tuple[tuple[str, str], int]] = []
        has_api_request_events = False
        events: list[dict[str, Any]] = []
        earliest_ts_ms: int | None = None

        with path.open("r", encoding="utf-8", errors="replace") as fh:
            for line in fh:
                line = line.strip()
                if not line:
                    continue
                try:
                    obj = json.loads(line)
                except json.JSONDecodeError:
                    continue
                if not isinstance(obj, dict):
                    continue
                ts_ms = parse_iso_timestamp_ms(obj.get("timestamp"))
                if ts_ms is not None and (earliest_ts_ms is None or ts_ms < earliest_ts_ms):
                    earliest_ts_ms = ts_ms
                if obj.get("type") == "api-request":
                    has_api_request_events = True
                events.append(obj)

        if since_ms is not None or until_ms is not None:
            session_ts_ms = earliest_ts_ms
            if session_ts_ms is None:
                try:
                    session_ts_ms = int(path.stat().st_mtime * 1000)
                except OSError:
                    session_ts_ms = None
            if session_ts_ms is None:
                continue
            if since_ms is not None and session_ts_ms < since_ms:
                continue
            if until_ms is not None and session_ts_ms >= until_ms:
                continue

        sessions_scanned += 1
        awaiting_compact_summary = False
        for obj in events:
            ev_type = obj.get("type")
            # Reset carried context on compaction boundary (skip intervening attachments before summary)
            if ev_type == "system" and obj.get("subtype") == "compact_boundary":
                segment_results.clear()
                compact_boundaries += 1
                awaiting_compact_summary = True
                continue
            if obj.get("isCompactSummary"):
                segment_results.clear()
                if not awaiting_compact_summary:
                    compact_boundaries += 1
                awaiting_compact_summary = False
                continue
            if ev_type in ("assistant", "api-request"):
                awaiting_compact_summary = False

            # Count subsequent API requests carrying prior tool results forward
            if (has_api_request_events and ev_type == "api-request") or (
                not has_api_request_events and ev_type == "assistant"
            ):
                if segment_results:
                    for key, rbytes in segment_results:
                        agg[key]["carried_byte_requests"] += rbytes
                        total_carried += rbytes

            msg = obj.get("message")
            if not isinstance(msg, dict):
                continue
            content = msg.get("content")
            if not isinstance(content, list):
                continue

            if ev_type == "assistant":
                for block in content:
                    if not isinstance(block, dict) or block.get("type") != "tool_use":
                        continue
                    tu_id = block.get("id")
                    name = str(block.get("name") or "unknown")
                    inp = block.get("input") if isinstance(block.get("input"), dict) else {}
                    if not isinstance(tu_id, str):
                        continue
                    read_path: str | None = None
                    unbounded_read = False
                    if name == "Bash":
                        tool_label = "Bash"
                        head = extract_command_head(str(inp.get("command") or ""))
                    elif name.startswith("mcp__"):
                        parts = name.split("__", 2)
                        if len(parts) == 3:
                            tool_label = f"mcp:{parts[1]}"
                            head = parts[2]
                        else:
                            tool_label = name
                            head = "-"
                    else:
                        tool_label = name
                        head = "-"
                        if name == "Read":
                            fp = inp.get("file_path") or inp.get("path")
                            if isinstance(fp, str) and fp:
                                read_path = fp
                            unbounded_read = inp.get("offset") is None and inp.get("limit") is None
                    tool_uses[tu_id] = (tool_label, head, read_path, unbounded_read)

            elif ev_type == "user":
                for block in content:
                    if not isinstance(block, dict) or block.get("type") != "tool_result":
                        continue
                    tu_id = block.get("tool_use_id")
                    if not isinstance(tu_id, str) or tu_id not in tool_uses:
                        continue
                    tool_label, head, read_path, unbounded_read = tool_uses[tu_id]
                    rbytes = payload_utf8_bytes(block.get("content"))
                    key = (tool_label, head)
                    row = agg[key]
                    row["calls"] += 1
                    row["bytes"] += rbytes
                    if block.get("is_error"):
                        row["errors"] += 1
                    total_tool_results += 1
                    total_bytes += rbytes
                    if tool_label == "Read":
                        read_calls += 1
                        read_bytes += rbytes
                        if unbounded_read:
                            unbounded_read_calls += 1
                            if not block.get("is_error") and payload_line_count(block.get("content")) > 300:
                                whole_file_reads_over_300_lines += 1
                                whole_file_reads_over_300_bytes += rbytes
                        else:
                            bounded_read_calls += 1
                    if read_path is not None:
                        if read_path in seen_read_paths:
                            row["repeated_reads"] += 1
                            row["repeated_read_bytes"] += rbytes
                            total_repeated_reads += 1
                            total_repeated_read_bytes += rbytes
                        else:
                            seen_read_paths.add(read_path)
                    if rbytes > 0:
                        segment_results.append((key, rbytes))

    rows_sorted = sorted(
        agg.items(),
        key=lambda kv: (-kv[1]["carried_byte_requests"], -kv[1]["bytes"], kv[0][0], kv[0][1]),
    )
    breakdown = []
    for (tool_label, head), stats in rows_sorted[:top_n]:
        calls = stats["calls"]
        breakdown.append(
            {
                "tool": tool_label,
                "command_head": head,
                "calls": calls,
                "bytes": stats["bytes"],
                "avg_bytes": round(stats["bytes"] / calls, 1) if calls else 0.0,
                "carried_byte_requests": stats["carried_byte_requests"],
                "carried_share_pct": round(100.0 * stats["carried_byte_requests"] / total_carried, 2)
                if total_carried > 0
                else 0.0,
                "repeated_reads": stats["repeated_reads"],
                "repeated_read_bytes": stats["repeated_read_bytes"],
                "errors": stats["errors"],
            }
        )

    return {
        "sessions_scanned": sessions_scanned,
        "compact_boundaries": compact_boundaries,
        "total_tool_results": total_tool_results,
        "total_bytes": total_bytes,
        "total_carried_byte_requests": total_carried,
        "total_repeated_reads": total_repeated_reads,
        "total_repeated_read_bytes": total_repeated_read_bytes,
        "read_metrics": {
            "read_calls": read_calls,
            "read_bytes": read_bytes,
            "read_bytes_per_session": round(read_bytes / sessions_scanned, 1) if sessions_scanned else 0.0,
            "bounded_read_calls": bounded_read_calls,
            "unbounded_read_calls": unbounded_read_calls,
            "whole_file_reads_over_300_lines": whole_file_reads_over_300_lines,
            "whole_file_reads_over_300_bytes": whole_file_reads_over_300_bytes,
            "whole_file_reads_over_300_per_session": round(
                whole_file_reads_over_300_lines / sessions_scanned, 3
            )
            if sessions_scanned
            else 0.0,
        },
        "unique_tool_heads": len(rows_sorted),
        "top_breakdown": breakdown,
    }


def _new_token_bucket() -> dict[str, Any]:
    return {
        "measurements": 0,
        "turns": set(),
        "chats": set(),
        "tasks": set(),
        "landed_tasks": set(),
        "input": 0,
        "output": 0,
        "cache_read": 0,
        "cache_write": 0,
        "uncached_input": 0,
        "reasoning": 0,
        "cache_known_measurements": 0,
        "cache_known_input": 0,
        "cache_read_known_measurements": 0,
        "cache_read_known_input": 0,
        "cache_write_known_measurements": 0,
        "cache_write_known_input": 0,
        "reasoning_known_measurements": 0,
    }


def _add_turn_to_bucket(
    bucket: dict[str, Any],
    turn: dict[str, Any],
    task_id: str | None,
    is_landed: bool,
) -> None:
    bucket["measurements"] += 1
    bucket["turns"].add(turn["turn_id"])
    bucket["chats"].add(turn["chat_id"])
    if task_id is not None:
        bucket["tasks"].add(task_id)
        if is_landed:
            bucket["landed_tasks"].add(task_id)
    inp = int(turn["input"])
    out = int(turn["output"])
    cr = parse_opt_int(turn.get("cache_read"))
    cw = parse_opt_int(turn.get("cache_write"))
    rs = parse_opt_int(turn.get("reasoning"))
    bucket["input"] += inp
    bucket["output"] += out
    if cr is not None:
        bucket["cache_read"] += cr
        bucket["cache_read_known_measurements"] += 1
        bucket["cache_read_known_input"] += inp
    if cw is not None:
        bucket["cache_write"] += cw
        bucket["cache_write_known_measurements"] += 1
        bucket["cache_write_known_input"] += inp
    if cr is not None and cw is not None:
        bucket["uncached_input"] += max(0, inp - cr - cw)
        bucket["cache_known_measurements"] += 1
        bucket["cache_known_input"] += inp
    if rs is not None:
        bucket["reasoning"] += rs
        bucket["reasoning_known_measurements"] += 1


def _finalize_bucket(bucket: dict[str, Any]) -> dict[str, Any]:
    total_rows = bucket["measurements"]
    known_in = bucket["cache_known_input"]
    cr_in = bucket["cache_read_known_input"]
    cw_in = bucket["cache_write_known_input"]
    cr_rows = bucket["cache_read_known_measurements"]
    cw_rows = bucket["cache_write_known_measurements"]
    both_rows = bucket["cache_known_measurements"]
    rs_rows = bucket["reasoning_known_measurements"]
    return {
        "measurements": total_rows,
        "turns": len(bucket["turns"]),
        "chats": len(bucket["chats"]),
        "tasks": len(bucket["tasks"]),
        "landed_tasks": len(bucket["landed_tasks"]),
        "input": bucket["input"],
        "cache_read": bucket["cache_read"] if cr_rows > 0 else None,
        "cache_write": bucket["cache_write"] if cw_rows > 0 else None,
        "uncached_input": bucket["uncached_input"] if both_rows > 0 else None,
        "cache_unknown_input": max(0, bucket["input"] - known_in),
        "output": bucket["output"],
        "reasoning": bucket["reasoning"] if rs_rows > 0 else None,
        "cache_known_measurements": both_rows,
        "cache_read_known_measurements": cr_rows,
        "cache_write_known_measurements": cw_rows,
        "cache_known_input": known_in,
        "cache_read_complete": total_rows > 0 and cr_rows == total_rows,
        "cache_write_complete": total_rows > 0 and cw_rows == total_rows,
        "cache_complete": total_rows > 0 and both_rows == total_rows,
        "cache_read_share_pct": round(100.0 * bucket["cache_read"] / cr_in, 2) if cr_in > 0 else None,
        "cache_write_share_pct": round(100.0 * bucket["cache_write"] / cw_in, 2) if cw_in > 0 else None,
        "uncached_share_pct": round(100.0 * bucket["uncached_input"] / known_in, 2) if known_in > 0 else None,
    }


def build_report(
    bundle_dirs: list[Path],
    turns_csvs: list[Path],
    sqlite_paths: list[Path],
    claude_dirs: list[Path],
    project_filter: str | None,
    build_filter: str | None,
    since_ms: int | None,
    until_ms: int | None,
    verify_bundles: bool,
    top_n: int,
) -> dict[str, Any]:
    # Reject overlapping bundle + turns.csv or duplicate turns.csv inputs before loading
    resolved_bundle_dirs = [d.resolve() for d in bundle_dirs]
    seen_csv_paths: set[Path] = set()
    for csv_path in turns_csvs:
        resolved_csv = csv_path.resolve()
        if resolved_csv in seen_csv_paths:
            raise ValueError(f"duplicate --turns-csv input: {csv_path}")
        seen_csv_paths.add(resolved_csv)
        for bdir in resolved_bundle_dirs:
            if resolved_csv == (bdir / "turns.csv") or bdir in resolved_csv.parents:
                raise ValueError(
                    f"overlapping inputs: --turns-csv {csv_path} belongs to --bundle {bdir}; "
                    "pass either --bundle or a standalone pre-filtered --turns-csv, not both"
                )

    bundles = [verify_and_load_bundle(d, verify=verify_bundles) for d in bundle_dirs]
    # Sort bundles deterministically matching report.rs: newest export first, then path
    bundles.sort(key=lambda b: (-int(b["manifest"]["exported_at_ms"]), b["path"]))

    # Merge snapshots across bundles (deduplicating per instance_id)
    manifests: list[dict[str, Any]] = []
    work_items: dict[tuple[str, str], dict[str, Any]] = {}
    chats: dict[tuple[str, str], dict[str, Any]] = {}
    outcomes: dict[tuple[str, str], dict[str, Any]] = {}
    turns: list[tuple[str, dict[str, Any]]] = []
    exporter_gaps: collections.Counter[str] = collections.Counter()
    seen_turns_by_inst: dict[str, set[str]] = collections.defaultdict(set)
    all_loaded_turn_ids: set[str] = set()

    for b in bundles:
        m = b["manifest"]
        snap = b["snapshot"]
        inst = str(m["instance_id"])
        manifests.append(
            {
                "instance_id": inst,
                "exported_at_ms": m["exported_at_ms"],
                "exporter_version": (m.get("exporter_build") or {}).get("version"),
                "exporter_revision": (m.get("exporter_build") or {}).get("revision"),
                "counts": m.get("counts"),
                "source": m.get("source"),
            }
        )
        for item in snap.get("work_items", []):
            work_items.setdefault((inst, item["id"]), item)
        for chat in snap.get("chats", []):
            chats.setdefault((inst, chat["id"]), chat)
        for outcome in snap.get("outcomes", []):
            outcomes.setdefault((inst, outcome["observation_id"]), outcome)
        for gap in snap.get("gaps", []):
            exporter_gaps[str(gap.get("kind") or "unknown")] += 1

        inst_seen = seen_turns_by_inst[inst]
        batch_turn_ids: set[str] = set()
        for t in snap.get("turns", []):
            if t["turn_id"] in inst_seen:
                continue
            batch_turn_ids.add(t["turn_id"])
            turns.append((inst, t))
        inst_seen.update(batch_turn_ids)
        all_loaded_turn_ids.update(batch_turn_ids)

    # Standalone pre-filtered turns.csv inputs (reject turn_id overlap across inputs)
    for idx, csv_path in enumerate(sorted(turns_csvs, key=lambda p: str(p))):
        inst = f"csv:{idx}"
        csv_rows = load_turns_csv(csv_path)
        csv_turn_ids = {t["turn_id"] for t in csv_rows}
        overlap = sorted(csv_turn_ids & all_loaded_turn_ids)
        if overlap:
            raise ValueError(
                f"overlapping inputs: {len(overlap)} turn_id(s) in {csv_path} "
                f"(first: {overlap[0]!r}) already appear in an earlier --bundle or --turns-csv input"
            )
        all_loaded_turn_ids.update(csv_turn_ids)
        for t in csv_rows:
            turns.append((inst, t))

    # Optional SQLite enrichment
    sqlite_data = (
        read_sqlite_enrichment(sqlite_paths, build_filter, since_ms, until_ms)
        if sqlite_paths
        else None
    )

    # Build/revision provenance inventory (across ALL turns before build_filter so defects are visible)
    turn_build_revisions: collections.Counter[tuple[str, str]] = collections.Counter()
    outcome_build_revisions: collections.Counter[tuple[str, str]] = collections.Counter()
    for _, t in turns:
        at_ms = int(t["at_ms"])
        if since_ms is not None and at_ms < since_ms:
            continue
        if until_ms is not None and at_ms >= until_ms:
            continue
        b = t.get("build") or {}
        turn_build_revisions[(str(b.get("version") or "unknown"), str(b.get("revision") or "unknown"))] += 1
    for o in outcomes.values():
        b = o.get("build") or {}
        outcome_build_revisions[(str(b.get("version") or "unknown"), str(b.get("revision") or "missing"))] += 1

    # Index outcomes by (inst, item_id)
    item_outcomes: dict[tuple[str, str], list[dict[str, Any]]] = collections.defaultdict(list)
    for (inst, _), o in outcomes.items():
        if o.get("item_id"):
            item_outcomes[(inst, o["item_id"])].append(o)

    # Filter turns by build & time window
    filtered_turns: list[tuple[str, dict[str, Any]]] = []
    for inst, t in turns:
        at_ms = int(t["at_ms"])
        if since_ms is not None and at_ms < since_ms:
            continue
        if until_ms is not None and at_ms >= until_ms:
            continue
        b_ver = (t.get("build") or {}).get("version") or "unknown"
        if build_filter is not None and b_ver != build_filter:
            continue
        filtered_turns.append((inst, t))

    # Determine landed tasks:
    #   strict_outcome_landed: outcome has landed==True or accepted==True
    #   tracker_done: work_item.status == "done"
    # Match analytics/report.rs: landed if outcome confirms completion OR tracker status is done
    outcome_landed_items: set[tuple[str, str]] = set()
    tracker_done_items: set[tuple[str, str]] = set()
    for key, item in work_items.items():
        if item.get("status") == "done":
            tracker_done_items.add(key)
    for key, obs_list in item_outcomes.items():
        if any(o.get("landed") is True or o.get("accepted") is True for o in obs_list):
            outcome_landed_items.add(key)
    effective_landed_items = outcome_landed_items | tracker_done_items

    # Helper to resolve role and task_class for a turn
    def resolve_role_and_class(inst: str, t: dict[str, Any]) -> tuple[str, str, str, str]:
        """Returns (recorded_role, effective_role, task_class, role_source)."""
        chat = chats.get((inst, t["chat_id"]))
        item_id = t.get("item_id") or (chat.get("item_id") if chat else None)
        item = work_items.get((inst, item_id)) if item_id else None
        obs = item_outcomes.get((inst, item_id), []) if item_id else []

        # Task class: recorded on work item or outcome
        t_class = "unrecorded"
        if item and item.get("class"):
            t_class = format_task_class(item.get("class"))
        else:
            for o in obs:
                if o.get("class"):
                    t_class = format_task_class(o.get("class"))
                    break

        # Role: recorded on chat, then outcome, then inferred from sqlite agentType
        rec_role = chat.get("role") if chat else None
        if not rec_role:
            obs_roles = sorted({o["role"] for o in obs if o.get("role")})
            if len(obs_roles) == 1:
                rec_role = obs_roles[0]
        if rec_role:
            return str(rec_role), str(rec_role), t_class, "recorded"

        if sqlite_data is not None:
            tmeta = sqlite_data["turn_meta"].get(t["turn_id"])
            if tmeta and tmeta.get("agent_type"):
                at = str(tmeta["agent_type"])
                return "unrecorded", f"agent:{at}", t_class, "sqlite_agent_type"
            primary_at = sqlite_data["chat_primary_agent"].get(t["chat_id"])
            if primary_at:
                return "unrecorded", f"agent:{primary_at}", t_class, "sqlite_agent_type"

        return "unrecorded", "unrecorded", t_class, "missing"

    overall_bucket = _new_token_bucket()
    by_build: dict[str, dict[str, Any]] = collections.defaultdict(_new_token_bucket)
    by_harness: dict[str, dict[str, Any]] = collections.defaultdict(_new_token_bucket)
    by_model: dict[str, dict[str, Any]] = collections.defaultdict(_new_token_bucket)
    by_role_class: dict[tuple[str, str], dict[str, Any]] = collections.defaultdict(_new_token_bucket)

    # Per-task aggregation for landed-task distributions
    # Key: (effective_role, task_class, task_key_str)
    per_task_role_class: dict[tuple[str, str, str], dict[str, Any]] = {}
    role_sources: collections.Counter[str] = collections.Counter()

    # Track unique turn_ids seen per task for request counting
    task_turns_by_role_class: dict[tuple[str, str, str], set[str]] = collections.defaultdict(set)
    turn_bundle_req_rows: collections.Counter[str] = collections.Counter()

    for inst, t in filtered_turns:
        chat = chats.get((inst, t["chat_id"]))
        item_id = t.get("item_id") or (chat.get("item_id") if chat else None)
        task_key = (inst, item_id) if item_id else None
        task_key_str = f"{inst}:{item_id}" if item_id else None
        is_landed = task_key in effective_landed_items if task_key else False

        b_ver = str((t.get("build") or {}).get("version") or "unknown")
        harness = str(t.get("harness") or "unknown")
        model = str(t.get("model") or "unknown")
        _, eff_role, t_class, r_src = resolve_role_and_class(inst, t)
        role_sources[r_src] += 1

        if t.get("scope") == "request":
            turn_bundle_req_rows[t["turn_id"]] += 1

        _add_turn_to_bucket(overall_bucket, t, task_key_str, is_landed)
        _add_turn_to_bucket(by_build[b_ver], t, task_key_str, is_landed)
        _add_turn_to_bucket(by_harness[harness], t, task_key_str, is_landed)
        _add_turn_to_bucket(by_model[model], t, task_key_str, is_landed)
        _add_turn_to_bucket(by_role_class[(eff_role, t_class)], t, task_key_str, is_landed)

        if task_key_str is not None:
            tk = (eff_role, t_class, task_key_str)
            rec = per_task_role_class.setdefault(
                tk,
                {
                    "landed": is_landed,
                    "input": 0,
                    "cache_read": 0,
                    "cache_write": 0,
                    "uncached_input": 0,
                    "output": 0,
                    "cache_read_known_rows": 0,
                    "cache_write_known_rows": 0,
                    "cache_known_rows": 0,
                    "total_rows": 0,
                },
            )
            rec["landed"] = rec["landed"] or is_landed
            rec["total_rows"] += 1
            rec["input"] += int(t["input"])
            rec["output"] += int(t["output"])
            cr = parse_opt_int(t.get("cache_read"))
            cw = parse_opt_int(t.get("cache_write"))
            if cr is not None:
                rec["cache_read"] += cr
                rec["cache_read_known_rows"] += 1
            if cw is not None:
                rec["cache_write"] += cw
                rec["cache_write_known_rows"] += 1
            if cr is not None and cw is not None:
                rec["uncached_input"] += max(0, int(t["input"]) - cr - cw)
                rec["cache_known_rows"] += 1
            task_turns_by_role_class[tk].add(t["turn_id"])

    # Per-landed-task distributions & requests per task by (role, task_class)
    role_class_rows: list[dict[str, Any]] = []
    requests_per_task_rows: list[dict[str, Any]] = []
    incomplete_landed_cache_cohorts: list[str] = []

    for (eff_role, t_class), bucket in sorted(
        by_role_class.items(), key=lambda kv: (-kv[1]["input"], kv[0][0], kv[0][1])
    ):
        fin = _finalize_bucket(bucket)
        landed_inputs: list[int] = []
        landed_cache_reads: list[int] = []
        landed_cache_writes: list[int] = []
        landed_uncached: list[int] = []
        landed_outputs: list[int] = []
        landed_turns_counts: list[int] = []
        landed_main_reqs: list[int] = []
        all_task_main_reqs: list[int] = []
        req_source = "sqlite_request_rows" if sqlite_data is not None else "bundle_request_scope_only"

        for (r, c, tk_str), rec in sorted(per_task_role_class.items()):
            if (r, c) != (eff_role, t_class):
                continue
            tids = task_turns_by_role_class[(r, c, tk_str)]
            task_reqs = 0
            has_req_data = False
            if sqlite_data is not None:
                for tid in tids:
                    rc = sqlite_data["turn_requests"].get(tid)
                    if rc is not None:
                        task_reqs += rc[0]
                        has_req_data = True
            else:
                for tid in tids:
                    if turn_bundle_req_rows.get(tid, 0) > 0:
                        task_reqs += turn_bundle_req_rows[tid]
                        has_req_data = True
            if has_req_data:
                all_task_main_reqs.append(task_reqs)
            if rec["landed"]:
                landed_inputs.append(rec["input"])
                landed_outputs.append(rec["output"])
                landed_turns_counts.append(len(tids))
                # Only include tasks with complete telemetry for each cache metric;
                # missing or partial telemetry must never enter distributions as zero.
                if rec["total_rows"] > 0 and rec["cache_read_known_rows"] == rec["total_rows"]:
                    landed_cache_reads.append(rec["cache_read"])
                if rec["total_rows"] > 0 and rec["cache_write_known_rows"] == rec["total_rows"]:
                    landed_cache_writes.append(rec["cache_write"])
                if rec["total_rows"] > 0 and rec["cache_known_rows"] == rec["total_rows"]:
                    landed_uncached.append(rec["uncached_input"])
                if has_req_data:
                    landed_main_reqs.append(task_reqs)

        landed_inputs.sort()
        landed_cache_reads.sort()
        landed_cache_writes.sort()
        landed_uncached.sort()
        landed_outputs.sort()
        landed_turns_counts.sort()
        landed_main_reqs.sort()
        all_task_main_reqs.sort()

        n_landed = len(landed_inputs)
        n_cr = len(landed_cache_reads)
        n_cw = len(landed_cache_writes)
        n_uc = len(landed_uncached)
        if n_landed > 0 and (n_cr < n_landed or n_cw < n_landed or n_uc < n_landed):
            incomplete_landed_cache_cohorts.append(
                f"{eff_role}/{t_class} (cache_read={n_cr}/{n_landed}, cache_write={n_cw}/{n_landed}, uncached={n_uc}/{n_landed})"
            )
        role_class_rows.append(
            {
                "role": eff_role,
                "task_class": t_class,
                **fin,
                "per_landed_task": {
                    "n": n_landed,
                    "cache_read_covered_n": n_cr,
                    "cache_write_covered_n": n_cw,
                    "uncached_covered_n": n_uc,
                    "cache_read_incomplete": n_landed > 0 and n_cr < n_landed,
                    "cache_write_incomplete": n_landed > 0 and n_cw < n_landed,
                    "uncached_incomplete": n_landed > 0 and n_uc < n_landed,
                    "input_mean": round(sum(landed_inputs) / n_landed, 1) if n_landed else None,
                    "input_median": median_float(landed_inputs) if n_landed else None,
                    "cache_read_mean": round(sum(landed_cache_reads) / n_cr, 1) if n_cr else None,
                    "cache_read_median": median_float(landed_cache_reads) if n_cr else None,
                    "cache_read_p90": percentile(landed_cache_reads, 90) if n_cr else None,
                    "cache_write_mean": round(sum(landed_cache_writes) / n_cw, 1) if n_cw else None,
                    "uncached_mean": round(sum(landed_uncached) / n_uc, 1) if n_uc else None,
                    "output_mean": round(sum(landed_outputs) / n_landed, 1) if n_landed else None,
                    "turns_median": median_float(landed_turns_counts) if n_landed else None,
                },
            }
        )
        requests_per_task_rows.append(
            {
                "role": eff_role,
                "task_class": t_class,
                "source": req_source,
                "landed_tasks_with_requests": len(landed_main_reqs),
                "landed_req_mean": round(sum(landed_main_reqs) / len(landed_main_reqs), 1)
                if landed_main_reqs
                else None,
                "landed_req_p50": percentile(landed_main_reqs, 50) if landed_main_reqs else None,
                "landed_req_p90": percentile(landed_main_reqs, 90) if landed_main_reqs else None,
                "landed_req_max": landed_main_reqs[-1] if landed_main_reqs else None,
                "all_tasks_with_requests": len(all_task_main_reqs),
                "all_req_mean": round(sum(all_task_main_reqs) / len(all_task_main_reqs), 1)
                if all_task_main_reqs
                else None,
                "all_req_p50": percentile(all_task_main_reqs, 50) if all_task_main_reqs else None,
                "all_req_p90": percentile(all_task_main_reqs, 90) if all_task_main_reqs else None,
                "all_req_max": all_task_main_reqs[-1] if all_task_main_reqs else None,
            }
        )

    # Context percentiles & fresh autonomous starting load (from sqlite context_samples)
    context_percentile_rows: list[dict[str, Any]] = []
    starting_load_rows: list[dict[str, Any]] = []
    mast_tool_payload_rows: list[dict[str, Any]] = []
    diag_categories: list[dict[str, Any]] = []
    flag_sets_report: dict[str, int] = {}

    if sqlite_data is not None:
        # Map chat_id -> context_window / role / model from bundle chats as fallbacks
        chat_window_fallback: dict[str, int] = {}
        chat_role_fallback: dict[str, str] = {}
        chat_model_fallback: dict[str, str] = {}
        for (_, cid), c in sorted(chats.items()):
            if c.get("context_window") and cid not in chat_window_fallback:
                chat_window_fallback[cid] = int(c["context_window"])
            if c.get("role") and cid not in chat_role_fallback:
                chat_role_fallback[cid] = str(c["role"])
            if is_known_model(c.get("model")) and cid not in chat_model_fallback:
                chat_model_fallback[cid] = str(c["model"])

        ctx_groups: dict[tuple[str, str, str], list[int]] = collections.defaultdict(list)
        for s in sqlite_data["context_samples"]:
            cid = s["chat_id"]
            role = chat_role_fallback.get(cid) or f"agent:{s['agent_type']}"
            model = s["model"] if is_known_model(s["model"]) else chat_model_fallback.get(cid, s["model"])
            win = s["window"] or chat_window_fallback.get(cid)
            win_label = str(win) if win is not None else "unrecorded"
            ctx_groups[(role, model, win_label)].append(s["tokens"])

        for (role, model, win_label), vals in sorted(
            ctx_groups.items(), key=lambda kv: (-len(kv[1]), kv[0][0], kv[0][1], kv[0][2])
        ):
            vals.sort()
            context_percentile_rows.append(
                {
                    "role": role,
                    "model": model,
                    "window": win_label,
                    "samples": len(vals),
                    "p50": percentile(vals, 50),
                    "p75": percentile(vals, 75),
                    "p90": percentile(vals, 90),
                    "p95": percentile(vals, 95),
                    "p99": percentile(vals, 99),
                    "max": vals[-1],
                }
            )

        # Fresh autonomous chat starting load (Plan §5 W9/W10)
        start_groups: dict[tuple[str, str, str], list[int]] = collections.defaultdict(list)
        for cid, (_, s) in sorted(sqlite_data["first_sample_per_chat"].items()):
            if s.get("session_start") != "fresh" or not s.get("parent_chat_id"):
                continue
            role = chat_role_fallback.get(cid) or f"agent:{s['agent_type']}"
            model = s["model"] if is_known_model(s["model"]) else chat_model_fallback.get(cid, s["model"])
            win = s["window"] or chat_window_fallback.get(cid)
            win_label = str(win) if win is not None else "unrecorded"
            start_groups[(role, model, win_label)].append(s["tokens"])

        for (role, model, win_label), vals in sorted(
            start_groups.items(), key=lambda kv: (-len(kv[1]), kv[0][0], kv[0][1], kv[0][2])
        ):
            vals.sort()
            starting_load_rows.append(
                {
                    "role": role,
                    "model": model,
                    "window": win_label,
                    "fresh_autonomous_chats": len(vals),
                    "p50": percentile(vals, 50),
                    "p90": percentile(vals, 90),
                    "max": vals[-1],
                }
            )

        # Mast MCP tool payload sizes
        for tool_name, st in sorted(
            sqlite_data["mast_tool_stats"].items(),
            key=lambda kv: (-sum(kv[1]["raw_results"]), -sum(kv[1]["retained_results"]), kv[0]),
        )[:top_n]:
            raw = sorted(st["raw_results"])
            ret = sorted(st["retained_results"])
            args = sorted(st["arg_sizes"])
            raw_sum = sum(raw)
            ret_sum = sum(ret)
            arg_sum = sum(args)
            mast_tool_payload_rows.append(
                {
                    "tool": tool_name,
                    "calls": max(st["tool_calls"], len(raw), len(ret)),
                    "raw_result_count": len(raw),
                    "raw_result_bytes": raw_sum,
                    "raw_result_mean": round(raw_sum / len(raw), 1) if raw else 0.0,
                    "raw_result_p50": percentile(raw, 50) if raw else 0,
                    "raw_result_p90": percentile(raw, 90) if raw else 0,
                    "raw_result_max": raw[-1] if raw else 0,
                    "retained_result_bytes": ret_sum,
                    "retained_result_mean": round(ret_sum / len(ret), 1) if ret else 0.0,
                    "arg_bytes": arg_sum,
                    "repeated_results": st["repeated"],
                    "errors": st["errors"],
                }
            )

        for cat, ct in sorted(
            sqlite_data["diag_category_totals"].items(),
            key=lambda kv: (-kv[1]["bytes"], -kv[1]["observations"], kv[0]),
        ):
            diag_categories.append(
                {
                    "category": cat,
                    "observations": ct["observations"],
                    "bytes": ct["bytes"],
                    "errors": ct["errors"],
                }
            )
        flag_sets_report = dict(sorted(sqlite_data["flag_sets"].items()))

    # Optional Claude transcript tool-byte breakdown
    claude_report = (
        analyze_claude_transcripts(
            claude_dirs,
            project_filter=project_filter,
            top_n=top_n,
            since_ms=since_ms,
            until_ms=until_ms,
        )
        if claude_dirs
        else None
    )

    # Gap inventory
    unknown_rev_turns = sum(
        cnt for (_, rev), cnt in turn_build_revisions.items() if known_str(rev) is None
    )
    total_all_turns = sum(turn_build_revisions.values())
    recorded_role_chats = sum(1 for c in chats.values() if c.get("role"))
    recorded_class_items = sum(1 for w in work_items.values() if w.get("class"))
    gaps: list[dict[str, Any]] = []
    if unknown_rev_turns > 0:
        gaps.append(
            {
                "metric": "build_revision",
                "status": "defect",
                "detail": f"{unknown_rev_turns}/{total_all_turns} measurement rows carry unknown/missing build_revision",
            }
        )
    if chats and recorded_role_chats == 0:
        gaps.append(
            {
                "metric": "chat.role",
                "status": "gap",
                "detail": f"0/{len(chats)} exported chats carry a recorded TaskRole (fell back to sqlite agentType where available)",
            }
        )
    if work_items and recorded_class_items == 0:
        gaps.append(
            {
                "metric": "work_item.class",
                "status": "gap",
                "detail": f"0/{len(work_items)} exported work items carry a recorded TaskClass",
            }
        )
    if not outcome_landed_items:
        gaps.append(
            {
                "metric": "outcome_landed",
                "status": "gap",
                "detail": f"0 outcome-confirmed landings in {len(outcomes)} outcome rows (used tracker status=done: {len(tracker_done_items)} items)",
            }
        )
    if incomplete_landed_cache_cohorts:
        gaps.append(
            {
                "metric": "landed_task_cache_coverage",
                "status": "gap",
                "detail": "incomplete cache telemetry excluded from landed-task distributions: "
                + "; ".join(incomplete_landed_cache_cohorts),
            }
        )
    if sqlite_data is None:
        gaps.append(
            {
                "metric": "sqlite_enrichment",
                "status": "not_provided",
                "detail": "pass --sqlite <token-usage.sqlite3> for context_samples percentiles, request counts, and Mast tool payloads",
            }
        )
    if claude_report is None:
        gaps.append(
            {
                "metric": "claude_transcripts",
                "status": "not_provided",
                "detail": "pass --claude-dir <dir> for local Claude tool-byte, carried-share, and repeated-read breakdown",
            }
        )
    if sqlite_data is not None and not flag_sets_report:
        gaps.append(
            {
                "metric": "feature_flag_diagnostics",
                "status": "gap",
                "detail": "0 feature-flag diagnostics rows present (expected on v0.3.0 baseline before v0.3.1 flags land)",
            }
        )

    return {
        "schema_version": 1,
        "filters": {
            "build": build_filter,
            "since_ms": since_ms,
            "until_ms": until_ms,
            "claude_project_filter": project_filter,
        },
        "manifests": manifests,
        "provenance": {
            "turn_build_revisions": [
                {"build": b, "revision": r, "measurements": cnt}
                for (b, r), cnt in sorted(turn_build_revisions.items())
            ],
            "outcome_build_revisions": [
                {"build": b, "revision": r, "outcomes": cnt}
                for (b, r), cnt in sorted(outcome_build_revisions.items())
            ],
            "sqlite_turn_build_revisions": [
                {"build": b, "revision": r, "turns": cnt}
                for (b, r), cnt in sorted(sqlite_data["db_build_revisions"].items())
            ]
            if sqlite_data is not None
            else [],
            "unknown_revision_measurements": unknown_rev_turns,
            "total_measurements_all_builds": total_all_turns,
            "exporter_gaps": dict(sorted(exporter_gaps.items())),
        },
        "totals": _finalize_bucket(overall_bucket),
        "by_build": [
            {"build": k, **_finalize_bucket(v)}
            for k, v in sorted(by_build.items(), key=lambda kv: (-kv[1]["input"], kv[0]))
        ],
        "by_harness": [
            {"harness": k, **_finalize_bucket(v)}
            for k, v in sorted(by_harness.items(), key=lambda kv: (-kv[1]["input"], kv[0]))
        ],
        "by_model": [
            {"model": k, **_finalize_bucket(v)}
            for k, v in sorted(by_model.items(), key=lambda kv: (-kv[1]["input"], kv[0]))
        ],
        "by_role_and_class": role_class_rows,
        "role_attribution_sources": dict(sorted(role_sources.items())),
        "requests_per_task": requests_per_task_rows,
        "context_percentiles": context_percentile_rows,
        "fresh_autonomous_starting_load": starting_load_rows,
        "mast_tool_payloads": mast_tool_payload_rows,
        "diagnostic_categories": diag_categories,
        "feature_flag_sets": flag_sets_report,
        "claude_transcript_tools": claude_report,
        "gaps": gaps,
    }


def render_markdown(report: dict[str, Any]) -> str:
    lines: list[str] = []
    filt = report["filters"]
    scope_desc = f"build={filt['build']}" if filt["build"] else "all builds"
    lines.append(f"# Mast Token-Efficiency Report ({scope_desc})")
    lines.append("")

    # Manifests & provenance
    lines.append("## 1. Export Manifests & Build Revision Provenance")
    lines.append("")
    if report["manifests"]:
        lines.append("| Instance ID | Exporter Build | Exporter Revision | Work Items | Chats | Measurements | Outcomes |")
        lines.append("|---|---|---|---:|---:|---:|---:|")
        for m in report["manifests"]:
            c = m.get("counts") or {}
            lines.append(
                f"| `{m['instance_id']}` | `{m['exporter_version'] or 'unknown'}` | "
                f"`{m['exporter_revision'] or 'unknown'}` | {fmt_int(c.get('work_items', 0))} | "
                f"{fmt_int(c.get('chats', 0))} | {fmt_int(c.get('measurements', 0))} | "
                f"{fmt_int(c.get('outcomes', 0))} |"
            )
        lines.append("")

    lines.append("| Build | Revision | Measurements | Status |")
    lines.append("|---|---|---:|---|")
    for row in report["provenance"]["turn_build_revisions"]:
        status = "measured" if known_str(row["revision"]) else "defect (`unknown`)"
        lines.append(
            f"| `{row['build']}` | `{row['revision']}` | {fmt_int(row['measurements'])} | {status} |"
        )
    lines.append("")

    # Overall totals & by build
    tot = report["totals"]
    lines.append("## 2. Token Totals & Cache Split")
    lines.append("")
    lines.append("| Slice | Turns | Tasks (Landed) | Total Input | Cache Read | Cache Write | Uncached Input | Output | Cache Read % | Cache Write % | Uncached % |")
    lines.append("|---|---:|---:|---:|---:|---:|---:|---:|---:|---:|---:|")

    def fmt_opt_int_metric(val: int | None, complete: bool) -> str:
        if val is None:
            return "gap"
        return fmt_int(val) if complete else f"{fmt_int(val)} (partial)"

    def bucket_row(label: str, b: dict[str, Any]) -> str:
        cr_pct = f"{b['cache_read_share_pct']:.1f}%" if b["cache_read_share_pct"] is not None else "gap"
        cw_pct = f"{b['cache_write_share_pct']:.1f}%" if b["cache_write_share_pct"] is not None else "gap"
        uc_pct = f"{b['uncached_share_pct']:.1f}%" if b["uncached_share_pct"] is not None else "gap"
        cr_val = fmt_opt_int_metric(b["cache_read"], b["cache_read_complete"])
        cw_val = fmt_opt_int_metric(b["cache_write"], b["cache_write_complete"])
        uc_val = fmt_opt_int_metric(b["uncached_input"], b["cache_complete"])
        return (
            f"| {label} | {fmt_int(b['turns'])} | {fmt_int(b['tasks'])} ({fmt_int(b['landed_tasks'])}) | "
            f"{fmt_int(b['input'])} | {cr_val} | {cw_val} | "
            f"{uc_val} | {fmt_int(b['output'])} | {cr_pct} | {cw_pct} | {uc_pct} |"
        )

    lines.append(bucket_row("**Total**", tot))
    for b in report["by_build"]:
        lines.append(bucket_row(f"build `{b['build']}`", b))
    lines.append("")

    # By role and task class (including per-landed-task)
    lines.append("## 3. Cached Input & Cache Split by Role and Task Class")
    lines.append("")
    lines.append(
        "| Role | Task Class | Tasks (Landed) | Cache Coverage (Landed) | Cache Read / Landed Task (Median) | Cache Read / Landed Task (Mean) | Cache Write / Landed Task (Mean) | Uncached / Landed Task (Mean) | Cache Read % | Cache Write % | Uncached % |"
    )
    lines.append("|---|---|---:|---:|---:|---:|---:|---:|---:|---:|---:|")

    def fmt_landed_metric(val: float | None, incomplete: bool) -> str:
        if val is None:
            return "gap"
        rendered = fmt_float(val, 0)
        return f"{rendered} (partial)" if incomplete else rendered

    for row in report["by_role_and_class"]:
        plt = row["per_landed_task"]
        n_l = plt["n"]
        if n_l == 0:
            cov = "0/0"
        elif plt["cache_read_incomplete"] or plt["cache_write_incomplete"] or plt["uncached_incomplete"]:
            if plt["cache_read_covered_n"] != plt["cache_write_covered_n"]:
                cov = f"r:{plt['cache_read_covered_n']} w:{plt['cache_write_covered_n']}/{n_l} (gap)"
            else:
                cov = f"{plt['uncached_covered_n']}/{n_l} (gap)"
        else:
            cov = f"{plt['uncached_covered_n']}/{n_l}"
        med_cr = fmt_landed_metric(plt["cache_read_median"], plt["cache_read_incomplete"])
        mean_cr = fmt_landed_metric(plt["cache_read_mean"], plt["cache_read_incomplete"])
        mean_cw = fmt_landed_metric(plt["cache_write_mean"], plt["cache_write_incomplete"])
        mean_uc = fmt_landed_metric(plt["uncached_mean"], plt["uncached_incomplete"])
        cr_pct = f"{row['cache_read_share_pct']:.1f}%" if row["cache_read_share_pct"] is not None else "gap"
        cw_pct = f"{row['cache_write_share_pct']:.1f}%" if row["cache_write_share_pct"] is not None else "gap"
        uc_pct = f"{row['uncached_share_pct']:.1f}%" if row["uncached_share_pct"] is not None else "gap"
        lines.append(
            f"| `{row['role']}` | `{row['task_class']}` | {fmt_int(row['tasks'])} ({fmt_int(row['landed_tasks'])}) | "
            f"{cov} | {med_cr} | {mean_cr} | {mean_cw} | {mean_uc} | {cr_pct} | {cw_pct} | {uc_pct} |"
        )
    lines.append("")

    # By harness & model
    lines.append("### By Harness")
    lines.append("")
    lines.append("| Harness | Turns | Tasks (Landed) | Total Input | Cache Read | Cache Write | Uncached Input | Output | Cache Read % | Cache Write % | Uncached % |")
    lines.append("|---|---:|---:|---:|---:|---:|---:|---:|---:|---:|---:|")
    for row in report["by_harness"]:
        lines.append(bucket_row(f"`{row['harness']}`", row))
    lines.append("")

    # Requests per task
    lines.append("## 4. Requests per Task")
    lines.append("")
    lines.append("| Role | Task Class | Source | Landed Tasks (w/ reqs) | Landed Mean | Landed p50 | Landed p90 | Landed Max | All Tasks (w/ reqs) | All p50 | All p90 |")
    lines.append("|---|---|---|---:|---:|---:|---:|---:|---:|---:|---:|")
    for row in report["requests_per_task"]:
        lm = fmt_float(row["landed_req_mean"], 1) if row["landed_req_mean"] is not None else "gap"
        lp50 = fmt_int(row["landed_req_p50"]) if row["landed_req_p50"] is not None else "gap"
        lp90 = fmt_int(row["landed_req_p90"]) if row["landed_req_p90"] is not None else "gap"
        lmax = fmt_int(row["landed_req_max"]) if row["landed_req_max"] is not None else "gap"
        ap50 = fmt_int(row["all_req_p50"]) if row["all_req_p50"] is not None else "gap"
        ap90 = fmt_int(row["all_req_p90"]) if row["all_req_p90"] is not None else "gap"
        lines.append(
            f"| `{row['role']}` | `{row['task_class']}` | `{row['source']}` | "
            f"{fmt_int(row['landed_tasks_with_requests'])} | {lm} | {lp50} | {lp90} | {lmax} | "
            f"{fmt_int(row['all_tasks_with_requests'])} | {ap50} | {ap90} |"
        )
    lines.append("")

    # Per-request context percentiles
    lines.append("## 5. Per-Request Context Percentiles (by Role, Model, Window)")
    lines.append("")
    if report["context_percentiles"]:
        lines.append("| Role | Model | Window | Samples | p50 | p75 | p90 | p95 | p99 | Max |")
        lines.append("|---|---|---|---:|---:|---:|---:|---:|---:|---:|")
        for row in report["context_percentiles"]:
            lines.append(
                f"| `{row['role']}` | `{row['model']}` | `{row['window']}` | {fmt_int(row['samples'])} | "
                f"{fmt_int(row['p50'])} | {fmt_int(row['p75'])} | {fmt_int(row['p90'])} | "
                f"{fmt_int(row['p95'])} | {fmt_int(row['p99'])} | {fmt_int(row['max'])} |"
            )
    else:
        lines.append("_No `context_samples` loaded (gap or `--sqlite` not provided)._")
    lines.append("")

    if report["fresh_autonomous_starting_load"]:
        lines.append("### Fresh Autonomous Chat Starting Load (Earliest `context_samples`)")
        lines.append("")
        lines.append("| Role | Model | Window | Fresh Autonomous Chats | p50 | p90 | Max |")
        lines.append("|---|---|---|---:|---:|---:|---:|")
        for row in report["fresh_autonomous_starting_load"]:
            lines.append(
                f"| `{row['role']}` | `{row['model']}` | `{row['window']}` | "
                f"{fmt_int(row['fresh_autonomous_chats'])} | {fmt_int(row['p50'])} | "
                f"{fmt_int(row['p90'])} | {fmt_int(row['max'])} |"
            )
        lines.append("")

    # Mast tool payload sizes
    lines.append("## 6. Mast Tool Payload Sizes (from `diagnostics`)")
    lines.append("")
    if report["mast_tool_payloads"]:
        lines.append("| Tool | Calls | Raw Result Bytes | Raw Mean | Raw p50 | Raw p90 | Raw Max | Retained Bytes | Arg Bytes | Repeated |")
        lines.append("|---|---:|---:|---:|---:|---:|---:|---:|---:|---:|")
        for row in report["mast_tool_payloads"]:
            lines.append(
                f"| `{row['tool']}` | {fmt_int(row['calls'])} | {fmt_int(row['raw_result_bytes'])} | "
                f"{fmt_float(row['raw_result_mean'], 0)} | {fmt_int(row['raw_result_p50'])} | "
                f"{fmt_int(row['raw_result_p90'])} | {fmt_int(row['raw_result_max'])} | "
                f"{fmt_int(row['retained_result_bytes'])} | {fmt_int(row['arg_bytes'])} | "
                f"{fmt_int(row['repeated_results'])} |"
            )
    else:
        lines.append("_No Mast tool diagnostics loaded (gap or `--sqlite` not provided)._")
    lines.append("")

    # Claude transcript tool-byte breakdown
    lines.append("## 7. Local Claude Transcript Tool-Byte Breakdown")
    lines.append("")
    cr = report["claude_transcript_tools"]
    if cr is not None:
        lines.append(
            f"Scanned **{fmt_int(cr['sessions_scanned'])}** sessions "
            f"({fmt_int(cr['compact_boundaries'])} compaction boundaries, "
            f"{fmt_int(cr['total_tool_results'])} tool results, "
            f"{fmt_int(cr['total_bytes'])} raw bytes, "
            f"{fmt_int(cr['total_carried_byte_requests'])} carried byte-requests, "
            f"{fmt_int(cr['total_repeated_reads'])} repeated file reads / "
            f"{fmt_int(cr['total_repeated_read_bytes'])} bytes)."
        )
        rm = cr.get("read_metrics")
        if rm is not None:
            lines.append(
                f"W6 `Read` discipline: **{fmt_int(rm['read_calls'])}** calls "
                f"({fmt_int(rm['bounded_read_calls'])} bounded, {fmt_int(rm['unbounded_read_calls'])} unbounded), "
                f"**{fmt_float(rm['read_bytes_per_session'], 1)}** `Read` bytes/session, "
                f"**{fmt_int(rm['whole_file_reads_over_300_lines'])}** unbounded `>300`-line whole-file reads "
                f"({rm['whole_file_reads_over_300_per_session']:.3f}/session, "
                f"{fmt_int(rm['whole_file_reads_over_300_bytes'])} bytes)."
            )
        lines.append("")
        lines.append("| Tool | Command Head | Calls | Raw Bytes | Avg Bytes | Carried Byte-Reqs | Carried Share | Repeated Reads | Repeated Read Bytes |")
        lines.append("|---|---|---:|---:|---:|---:|---:|---:|---:|")
        for row in cr["top_breakdown"]:
            lines.append(
                f"| `{row['tool']}` | `{row['command_head']}` | {fmt_int(row['calls'])} | "
                f"{fmt_int(row['bytes'])} | {fmt_float(row['avg_bytes'], 0)} | "
                f"{fmt_int(row['carried_byte_requests'])} | {row['carried_share_pct']:.2f}% | "
                f"{fmt_int(row['repeated_reads'])} | {fmt_int(row['repeated_read_bytes'])} |"
            )
    else:
        lines.append("_No Claude transcript directory provided (`--claude-dir`)._")
    lines.append("")

    # Gaps
    lines.append("## 8. Evidence Gaps & Defects")
    lines.append("")
    if report["gaps"]:
        lines.append("| Metric | Status | Detail |")
        lines.append("|---|---|---|")
        for g in report["gaps"]:
            lines.append(f"| `{g['metric']}` | `{g['status']}` | {g['detail']} |")
    else:
        lines.append("_None._")
    lines.append("")
    return "\n".join(lines)


def parse_args(argv: list[str]) -> argparse.Namespace:
    parser = argparse.ArgumentParser(
        description="Read-only token-efficiency report from Mast analytics bundles, turns.csv, SQLite ledger, and Claude transcripts."
    )
    parser.add_argument(
        "--bundle",
        action="append",
        default=[],
        type=Path,
        help="Path to an exported `mast analytics export` bundle directory (repeatable).",
    )
    parser.add_argument(
        "--turns-csv",
        action="append",
        default=[],
        type=Path,
        help=(
            "Path to a standalone turns.csv file (repeatable). Rows MUST already be "
            "pre-filtered by Mast's billing FILTER (crates/engine/src/token_usage/query.rs). "
            "Must not overlap with any --bundle or other --turns-csv input."
        ),
    )
    parser.add_argument(
        "--sqlite",
        action="append",
        default=[],
        type=Path,
        help="Optional read-only path to token-usage.sqlite3 (or .backup copy) for context samples, request counts, and Mast tool diagnostics (repeatable).",
    )
    parser.add_argument(
        "--claude-dir",
        action="append",
        default=[],
        type=Path,
        help="Optional read-only path to Claude Code JSONL transcripts directory (repeatable).",
    )
    parser.add_argument(
        "--claude-project-filter",
        default=None,
        help="Optional substring filter on Claude JSONL transcript paths (e.g. '-Work-mast').",
    )
    parser.add_argument(
        "--build",
        default=None,
        help="Filter metrics to a specific Mast build version (e.g. '0.3.0').",
    )
    parser.add_argument(
        "--since-ms",
        type=int,
        default=None,
        help="Include turns at or after this Unix millisecond timestamp.",
    )
    parser.add_argument(
        "--until-ms",
        type=int,
        default=None,
        help="Include turns strictly before this Unix millisecond timestamp.",
    )
    parser.add_argument(
        "--no-verify",
        action="store_true",
        help="Skip SHA256SUMS verification on bundle directories.",
    )
    parser.add_argument(
        "--top",
        type=int,
        default=20,
        help="Maximum rows for top tool-byte and Mast tool payload tables (default: 20).",
    )
    parser.add_argument(
        "--format",
        choices=("markdown", "json"),
        default="markdown",
        help="Output format (default: markdown).",
    )
    args = parser.parse_args(argv)
    if not args.bundle and not args.turns_csv and not args.sqlite and not args.claude_dir:
        parser.error("supply at least one of --bundle, --turns-csv, --sqlite, or --claude-dir")
    return args


def main(argv: list[str] | None = None) -> int:
    args = parse_args(sys.argv[1:] if argv is None else argv)
    try:
        report = build_report(
            bundle_dirs=args.bundle,
            turns_csvs=args.turns_csv,
            sqlite_paths=args.sqlite,
            claude_dirs=args.claude_dir,
            project_filter=args.claude_project_filter,
            build_filter=args.build,
            since_ms=args.since_ms,
            until_ms=args.until_ms,
            verify_bundles=not args.no_verify,
            top_n=max(1, args.top),
        )
    except ValueError as exc:
        sys.stderr.write(f"error: {exc}\n")
        return 2
    if args.format == "json":
        sys.stdout.write(json.dumps(report, indent=2, sort_keys=True) + "\n")
    else:
        sys.stdout.write(render_markdown(report))
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
