#!/usr/bin/env python3
"""Unit tests for scripts/analytics/token-efficiency-report.py."""

from __future__ import annotations

import hashlib
import json
from pathlib import Path
import sqlite3
import subprocess
import sys
import tempfile
import unittest


REPO_ROOT = Path(__file__).resolve().parents[2]
SCRIPT = REPO_ROOT / "scripts" / "analytics" / "token-efficiency-report.py"


def write_bundle(
    bundle_dir: Path,
    instance_id: str,
    exporter_rev: str,
    snapshot: dict,
    exported_at_ms: int = 1_796_000_000_000,
) -> None:
    bundle_dir.mkdir(parents=True, exist_ok=True)
    manifest = {
        "schema_version": 1,
        "instance_id": instance_id,
        "exported_at_ms": exported_at_ms,
        "exporter_build": {"version": "0.3.0", "revision": exporter_rev},
        "counts": {
            "work_items": len(snapshot["work_items"]),
            "chats": len(snapshot["chats"]),
            "measurements": len(snapshot["turns"]),
            "outcomes": len(snapshot["outcomes"]),
        },
        "source": "local_read_snapshot",
    }
    csv_lines = [
        "turn_id,chat_id,item_id,at_ms,harness,model,measurement_role,scope,input,output,cache_read,cache_write,reasoning,build,build_revision\r\n"
    ]
    for t in snapshot["turns"]:
        b = t["build"]
        fields = [
            t["turn_id"],
            t["chat_id"],
            t.get("item_id") or "",
            str(t["at_ms"]),
            t.get("harness") or "",
            t["model"],
            t["measurement_role"],
            t["scope"],
            str(t["input"]),
            str(t["output"]),
            "" if t["cache_read"] is None else str(t["cache_read"]),
            "" if t["cache_write"] is None else str(t["cache_write"]),
            "" if t["reasoning"] is None else str(t["reasoning"]),
            b.get("version") or "",
            b.get("revision") or "",
        ]
        csv_lines.append(",".join(fields) + "\r\n")

    files = {
        "manifest.json": (json.dumps(manifest, indent=2) + "\n").encode("utf-8"),
        "snapshot.json": (json.dumps(snapshot, indent=2) + "\n").encode("utf-8"),
        "turns.csv": "".join(csv_lines).encode("utf-8"),
    }
    sums = []
    for name in ("manifest.json", "snapshot.json", "turns.csv"):
        (bundle_dir / name).write_bytes(files[name])
        sums.append(f"{hashlib.sha256(files[name]).hexdigest()}  {name}\n")
    (bundle_dir / "SHA256SUMS").write_text("".join(sums), encoding="utf-8")


def write_sqlite(db_path: Path) -> None:
    conn = sqlite3.connect(db_path)
    conn.executescript(
        """
        CREATE TABLE turns(id TEXT PRIMARY KEY, chat TEXT NOT NULL, activity TEXT NOT NULL,
            configuration TEXT NOT NULL, at INTEGER NOT NULL, status TEXT NOT NULL, context TEXT NOT NULL);
        CREATE TABLE measurements(turn_id TEXT NOT NULL, source TEXT NOT NULL, model TEXT NOT NULL,
            role TEXT NOT NULL, scope TEXT NOT NULL, input INTEGER NOT NULL, output INTEGER NOT NULL,
            cache_read INTEGER, cache_write INTEGER, reasoning INTEGER, PRIMARY KEY(turn_id, source));
        CREATE TABLE context_samples(turn_id TEXT NOT NULL, role TEXT NOT NULL, parent TEXT NOT NULL,
            at INTEGER NOT NULL, tokens INTEGER, window INTEGER, PRIMARY KEY(turn_id, parent, at));
        CREATE TABLE diagnostics(turn_id TEXT NOT NULL, source TEXT NOT NULL, category TEXT NOT NULL,
            label TEXT NOT NULL, revision TEXT, channel TEXT, bytes INTEGER NOT NULL, stage TEXT NOT NULL,
            method TEXT NOT NULL, is_error INTEGER, signature TEXT, elapsed_ms INTEGER,
            PRIMARY KEY(turn_id, source, category, stage));
        """
    )
    ctx_w1 = json.dumps(
        {
            "agentType": "worker",
            "parentChatId": "mgr-1",
            "workItemId": "item-1",
            "harness": "ClaudeCode",
            "configuredModel": "claude-sonnet-5-5",
            "sessionStart": "fresh",
            "build": "0.3.0",
            "buildRevision": "unknown",
        }
    )
    ctx_w2 = json.dumps(
        {
            "agentType": "worker",
            "parentChatId": "mgr-1",
            "workItemId": "item-2",
            "harness": "ClaudeCode",
            "configuredModel": "claude-sonnet-5-5",
            "sessionStart": "fresh",
            "build": "0.3.0",
            "buildRevision": "abc1234",
        }
    )
    conn.execute("INSERT INTO turns VALUES('t1','c1','Work-item automation','cfg',1000,'completed',?)", (ctx_w1,))
    conn.execute("INSERT INTO turns VALUES('t2','c2','Work-item automation','cfg',2000,'completed',?)", (ctx_w2,))
    for i in range(3):
        conn.execute(
            "INSERT INTO measurements VALUES('t1',?,'claude-sonnet-5-5','main','request',100,10,80,15,NULL)",
            (f"r{i}",),
        )
    for i in range(2):
        conn.execute(
            "INSERT INTO measurements VALUES('t2',?,'claude-sonnet-5-5','main','request',200,20,160,30,NULL)",
            (f"r{i}",),
        )
    # Zero-token init placeholder should be skipped for starting load
    conn.execute("INSERT INTO context_samples VALUES('t1','main','p',1000,0,200000)")
    conn.execute("INSERT INTO context_samples VALUES('t1','main','p',1001,25000,200000)")
    conn.execute("INSERT INTO context_samples VALUES('t1','main','p',1002,60000,200000)")
    conn.execute("INSERT INTO context_samples VALUES('t2','main','p',2001,30000,200000)")
    conn.execute(
        "INSERT INTO diagnostics VALUES('t1','s1','toolResult','mast-agent/read_chat',NULL,'mcp',12000,'harnessResponse','bytesOnly',0,'sig1',10)"
    )
    conn.execute(
        "INSERT INTO diagnostics VALUES('t1','s2','toolResult','mast-agent/read_chat',NULL,'mcp',12000,'harnessResponse','bytesOnly',0,'sig1',12)"
    )
    conn.execute(
        "INSERT INTO diagnostics VALUES('t1','s1','retainedToolResult','mast-agent/read_chat',NULL,'mcp',4000,'retainedTranscript','bytesOnly',0,'sig1',NULL)"
    )
    conn.execute(
        "INSERT INTO diagnostics VALUES('t1','s1','toolArguments','mast-agent/read_chat',NULL,'mcp',120,'harnessCall','bytesOnly',0,NULL,NULL)"
    )
    conn.commit()
    conn.close()


def write_claude_transcript(path: Path) -> None:
    events = [
        {
            "type": "assistant",
            "message": {
                "content": [
                    {"type": "tool_use", "id": "tu1", "name": "Read", "input": {"file_path": "/repo/a.rs"}},
                    {
                        "type": "tool_use",
                        "id": "tu2",
                        "name": "Bash",
                        "input": {"command": "cd /repo && FOO=1 git status -sb"},
                    },
                    {
                        "type": "tool_use",
                        "id": "tu3",
                        "name": "mcp__mast-agent__artifact_render_check",
                        "input": {"path": "/tmp/a.html"},
                    },
                ]
            },
        },
        {
            "type": "user",
            "message": {
                "content": [
                    {"type": "tool_result", "tool_use_id": "tu1", "content": "x" * 100},
                    {"type": "tool_result", "tool_use_id": "tu2", "content": "y" * 50},
                    {"type": "tool_result", "tool_use_id": "tu3", "content": "z" * 400},
                ]
            },
        },
        {"type": "api-request"},
        {
            "type": "assistant",
            "message": {
                "content": [
                    {"type": "tool_use", "id": "tu4", "name": "Read", "input": {"file_path": "/repo/a.rs"}}
                ]
            },
        },
        {
            "type": "user",
            "message": {
                "content": [
                    {"type": "tool_result", "tool_use_id": "tu4", "content": "x" * 100},
                ]
            },
        },
        {"type": "api-request"},
        {"type": "system", "subtype": "compact_boundary"},
        {"type": "attachment"},
        {"type": "user", "isCompactSummary": True, "message": {"content": "summary"}},
        {"type": "api-request"},
    ]
    path.write_text("\n".join(json.dumps(e) for e in events) + "\n", encoding="utf-8")


class TokenEfficiencyReportTests(unittest.TestCase):
    def run_cli(self, *args: str) -> subprocess.CompletedProcess[str]:
        return subprocess.run(
            [sys.executable, "-I", str(SCRIPT), *args],
            capture_output=True,
            text=True,
            check=False,
        )

    def test_full_report_and_determinism(self) -> None:
        with tempfile.TemporaryDirectory() as td:
            root = Path(td)
            bundle_dir = root / "bundle"
            snapshot = {
                "work_items": [
                    {
                        "id": "item-1",
                        "parent_id": None,
                        "title": "W1-T1 task one",
                        "status": "done",
                        "evidence": {"w_task": "W1-T1", "branch": "work/a", "landing_sha": None},
                        "class": {
                            "class": {"role": "implementer", "domain": "engine", "complexity": "standard"},
                            "source": "recorded",
                        },
                    },
                    {
                        "id": "item-2",
                        "parent_id": None,
                        "title": "W1-T2 task two",
                        "status": "done",
                        "evidence": {"w_task": "W1-T2", "branch": "work/b", "landing_sha": None},
                        "class": {
                            "class": {"role": "implementer", "domain": "engine", "complexity": "standard"},
                            "source": "recorded",
                        },
                    },
                ],
                "chats": [
                    {
                        "id": "c1",
                        "item_id": "item-1",
                        "role": "implementer",
                        "harness": "ClaudeCode",
                        "model": "claude-sonnet-5-5",
                        "effort": "medium",
                        "context_window": 200000,
                        "parent_id": "mgr-1",
                        "successor_id": None,
                    },
                    {
                        "id": "c2",
                        "item_id": "item-2",
                        "role": "implementer",
                        "harness": "ClaudeCode",
                        "model": "claude-sonnet-5-5",
                        "effort": "medium",
                        "context_window": 200000,
                        "parent_id": "mgr-1",
                        "successor_id": None,
                    },
                ],
                "turns": [
                    {
                        "turn_id": "t1",
                        "chat_id": "c1",
                        "item_id": "item-1",
                        "at_ms": 1000,
                        "harness": "ClaudeCode",
                        "model": "claude-sonnet-5-5",
                        "measurement_role": "unknown",
                        "scope": "turnIncludingChildren",
                        "input": 1000,
                        "output": 100,
                        "cache_read": 900,
                        "cache_write": 80,
                        "reasoning": None,
                        "build": {"version": "0.3.0", "revision": "unknown"},
                    },
                    {
                        "turn_id": "t2",
                        "chat_id": "c2",
                        "item_id": "item-2",
                        "at_ms": 2000,
                        "harness": "ClaudeCode",
                        "model": "claude-sonnet-5-5",
                        "measurement_role": "unknown",
                        "scope": "turnIncludingChildren",
                        "input": 2000,
                        "output": 200,
                        "cache_read": 1700,
                        "cache_write": 200,
                        "reasoning": None,
                        "build": {"version": "0.3.0", "revision": "abc1234"},
                    },
                ],
                "outcomes": [],
                "gaps": [],
            }
            write_bundle(bundle_dir, "inst-1", "deadbeef", snapshot)
            db_path = root / "token-usage.sqlite3"
            write_sqlite(db_path)
            claude_dir = root / "claude"
            claude_dir.mkdir()
            write_claude_transcript(claude_dir / "session1.jsonl")

            args = [
                "--bundle",
                str(bundle_dir),
                "--sqlite",
                str(db_path),
                "--claude-dir",
                str(claude_dir),
                "--build",
                "0.3.0",
            ]
            run1_json = self.run_cli(*args, "--format", "json")
            run2_json = self.run_cli(*args, "--format", "json")
            self.assertEqual(run1_json.returncode, 0, run1_json.stderr)
            self.assertEqual(run1_json.stdout, run2_json.stdout)

            run1_md = self.run_cli(*args, "--format", "markdown")
            run2_md = self.run_cli(*args, "--format", "markdown")
            self.assertEqual(run1_md.returncode, 0, run1_md.stderr)
            self.assertEqual(run1_md.stdout, run2_md.stdout)

            data = json.loads(run1_json.stdout)
            self.assertEqual(data["totals"]["input"], 3000)
            self.assertEqual(data["totals"]["cache_read"], 2600)
            self.assertEqual(data["totals"]["cache_write"], 280)
            self.assertEqual(data["totals"]["uncached_input"], 120)
            self.assertEqual(data["totals"]["cache_unknown_input"], 0)
            self.assertEqual(data["provenance"]["unknown_revision_measurements"], 1)

            rc = data["by_role_and_class"][0]
            self.assertEqual(rc["role"], "implementer")
            self.assertEqual(rc["task_class"], "engine/standard")
            self.assertEqual(rc["landed_tasks"], 2)
            self.assertEqual(rc["per_landed_task"]["cache_read_median"], 1300.0)
            self.assertEqual(rc["per_landed_task"]["cache_write_mean"], 140.0)
            self.assertEqual(rc["per_landed_task"]["uncached_mean"], 60.0)

            reqs = data["requests_per_task"][0]
            self.assertEqual(reqs["landed_tasks_with_requests"], 2)
            self.assertEqual(reqs["landed_req_mean"], 2.5)
            self.assertEqual(reqs["landed_req_max"], 3)

            # Starting load skips 0-token placeholder: [25000, 30000]
            sl = data["fresh_autonomous_starting_load"][0]
            self.assertEqual(sl["role"], "implementer")
            self.assertEqual(sl["fresh_autonomous_chats"], 2)
            self.assertEqual(sl["p50"], 25000)
            self.assertEqual(sl["max"], 30000)

            # Mast tool payloads
            mp = data["mast_tool_payloads"][0]
            self.assertEqual(mp["tool"], "mast-agent/read_chat")
            self.assertEqual(mp["raw_result_bytes"], 24000)
            self.assertEqual(mp["retained_result_bytes"], 4000)
            self.assertEqual(mp["arg_bytes"], 120)
            self.assertEqual(mp["repeated_results"], 1)

            # Claude transcript breakdown:
            # tu1 (Read 100B): carried across 2 api-requests before compact -> 200
            # tu4 (Read 100B, repeated read): carried across 1 api-request before compact -> 100; total Read=300
            # tu2 (Bash git 50B): carried across 2 api-requests -> 100
            # tu3 (mcp:mast-agent artifact_render_check 400B): carried across 2 api-requests -> 800
            # After compact_boundary, 3rd api-request carries 0 bytes!
            ct = data["claude_transcript_tools"]
            self.assertEqual(ct["compact_boundaries"], 1)
            self.assertEqual(ct["total_repeated_reads"], 1)
            self.assertEqual(ct["total_repeated_read_bytes"], 100)
            self.assertEqual(ct["total_carried_byte_requests"], 1200)
            by_key = {(r["tool"], r["command_head"]): r for r in ct["top_breakdown"]}
            self.assertEqual(by_key[("mcp:mast-agent", "artifact_render_check")]["carried_byte_requests"], 800)
            self.assertEqual(by_key[("Read", "-")]["carried_byte_requests"], 300)
            self.assertEqual(by_key[("Read", "-")]["repeated_reads"], 1)
            self.assertEqual(by_key[("Bash", "git")]["carried_byte_requests"], 100)

    def test_turns_csv_fallback_and_tamper_detection(self) -> None:
        with tempfile.TemporaryDirectory() as td:
            root = Path(td)
            bundle_dir = root / "bundle"
            snapshot = {
                "work_items": [],
                "chats": [],
                "turns": [
                    {
                        "turn_id": "t1",
                        "chat_id": "c1",
                        "item_id": None,
                        "at_ms": 1000,
                        "harness": "Antigravity",
                        "model": "gemini-4-neon",
                        "measurement_role": "main",
                        "scope": "turn",
                        "input": 500,
                        "output": 50,
                        "cache_read": None,
                        "cache_write": None,
                        "reasoning": None,
                        "build": {"version": "0.3.0", "revision": "unknown"},
                    }
                ],
                "outcomes": [],
                "gaps": [],
            }
            write_bundle(bundle_dir, "inst-2", "unknown", snapshot)

            # Standalone turns.csv mode works cleanly
            csv_res = self.run_cli("--turns-csv", str(bundle_dir / "turns.csv"), "--format", "json")
            self.assertEqual(csv_res.returncode, 0, csv_res.stderr)
            csv_data = json.loads(csv_res.stdout)
            self.assertEqual(csv_data["totals"]["input"], 500)
            self.assertEqual(csv_data["totals"]["cache_unknown_input"], 500)
            self.assertIsNone(csv_data["totals"]["cache_read_share_pct"])

            # Tampering with snapshot.json fails SHA256SUMS verification
            (bundle_dir / "snapshot.json").write_text("{}\n", encoding="utf-8")
            bad_res = self.run_cli("--bundle", str(bundle_dir), "--format", "json")
            self.assertNotEqual(bad_res.returncode, 0)
            self.assertIn("SHA256SUMS mismatch", bad_res.stderr)


if __name__ == "__main__":
    unittest.main()
