//! `harness_tokens_since` (the quota broker's estimate) leaves out the
//! optional predicates it does not use, so SQLite reaches the turns through
//! `turns_time` instead of scanning every measurement.

use super::*;
use super::super::query::{FILTER, HARNESS_TOKENS_SINCE};

/// The query `harness_tokens_since` ran before: the shared filter with its
/// unused predicates bound to NULL.
fn old_harness_tokens_since(db: &Connection, harness: &str, since_ms: i64) -> u64 {
    db.query_row(
        &format!("SELECT COALESCE(SUM(m.input+m.output),0) {FILTER} AND json_extract(t.context,'$.harness')=?6"),
        params![None::<String>, since_ms, None::<i64>, None::<String>, None::<String>, harness],
        |row| row.get(0),
    )
    .unwrap()
}

fn plan(db: &Connection, sql: &str, params: &[(&str, &dyn rusqlite::ToSql)]) -> Vec<String> {
    let mut statement = db.prepare(&format!("EXPLAIN QUERY PLAN {sql}")).unwrap();
    statement.query_map(params, |row| row.get::<_, String>(3)).unwrap().map(Result::unwrap).collect()
}

/// A ledger with every scope the billing rules distinguish, across three
/// harnesses (and none), at times spread over a day.
fn seeded() -> (tempfile::TempDir, TokenUsage, Connection) {
    let dir = tempfile::tempdir().unwrap();
    let store = TokenUsage::open(dir.path()).unwrap();
    let db = Connection::open(dir.path().join("token-usage.sqlite3")).unwrap();
    let harnesses = [Some("Codex"), Some("ClaudeCode"), Some("Antigravity"), None];
    // (scope, role, model) per measurement of a turn; each turn takes a
    // rotating subset so supersession has something to decide.
    let shapes: [&[(&str, &str, &str)]; 6] = [
        &[("request", "main", "large"), ("request", "main", "large"), ("turn", "main", "large")],
        &[("request", "main", "large"), ("request", "subagent", "small")],
        &[("legacy", "main", "large")],
        &[("legacy", "main", "large"), ("turn", "main", "large")],
        &[("request", "main", "large"), ("turnIncludingChildren", "main", "large"), ("request", "subagent", "small")],
        &[("resumeBaseline", "main", "large"), ("request", "main", "small")],
    ];
    let mut source = 0;
    for turn in 0..240_i64 {
        let harness = harnesses[(turn % 4) as usize];
        let context = harness.map_or_else(|| "{}".to_owned(), |h| format!("{{\"harness\":\"{h}\"}}"));
        let id = format!("turn-{turn}");
        db.execute(
            "INSERT INTO turns(id,chat,activity,configuration,at,status,context) VALUES(?1,?2,'Conversation','cfg',?3,'completed',?4)",
            params![id, format!("chat-{}", turn % 7), 1_000_000 + turn * 360_000, context],
        )
        .unwrap();
        for (scope, role, model) in shapes[(turn % 6) as usize] {
            source += 1;
            db.execute(
                "INSERT INTO measurements(turn_id,source,model,role,scope,input,output) VALUES(?1,?2,?3,?4,?5,?6,?7)",
                params![id, format!("source-{source}"), model, role, scope, 100 + source, 10 + turn],
            )
            .unwrap();
        }
    }
    (dir, store, db)
}

#[test]
fn harness_tokens_since_matches_the_old_query() {
    let (_dir, store, db) = seeded();
    let mut nonzero = 0;
    for harness in ["Codex", "ClaudeCode", "Antigravity", "Cursor"] {
        for since in [0, 1_000_000, 1_000_000 + 100 * 360_000, 1_000_000 + 239 * 360_000, i64::MAX] {
            let new = store.harness_tokens_since(harness, since).unwrap();
            assert_eq!(new, old_harness_tokens_since(&db, harness, since), "{harness} since {since}");
            nonzero += usize::from(new > 0);
        }
    }
    assert!(nonzero >= 9, "the seed must exercise non-empty totals ({nonzero})");
}

#[test]
fn harness_tokens_since_reaches_turns_through_the_time_index() {
    let (_dir, _store, db) = seeded();
    let new = plan(&db, HARNESS_TOKENS_SINCE, &[(":since", &0_i64), (":harness", &"Codex")]);
    assert!(new.iter().any(|step| step.contains("turns_time")), "plan: {new:?}");
    assert!(!new.iter().any(|step| step == "SCAN m"), "plan: {new:?}");
    // What it replaced: the NULL-bound filter scans every measurement.
    let old = plan(
        &db,
        &format!("SELECT COALESCE(SUM(m.input+m.output),0) {FILTER} AND json_extract(t.context,'$.harness')=?6"),
        &[],
    );
    assert!(!old.iter().any(|step| step.contains("turns_time")), "plan: {old:?}");
}

/// Old and new query time on a laptop-sized ledger (110k measurements over
/// ~20k turns, a month of history), for the quota estimate's 5-hour window.
/// `cargo test -p mast-engine --release --lib quota_query::harness_tokens_since_bench -- --ignored --nocapture`
#[test]
#[ignore = "timing; desktop measurement"]
fn harness_tokens_since_bench() {
    let turns = std::env::var("MAST_BENCH_TURNS").ok().and_then(|v| v.parse().ok()).unwrap_or(20_000_i64);
    let dir = tempfile::tempdir().unwrap();
    let store = TokenUsage::open(dir.path()).unwrap();
    let mut db = Connection::open(dir.path().join("token-usage.sqlite3")).unwrap();
    let now = 1_800_000_000_000_i64;
    let span = 30 * 24 * 3_600_000_i64;
    let harnesses = ["Codex", "ClaudeCode", "Antigravity"];
    let tx = db.transaction().unwrap();
    let mut measurements = 0;
    for turn in 0..turns {
        let id = format!("turn-{turn}");
        let context = format!("{{\"harness\":\"{}\"}}", harnesses[(turn % 3) as usize]);
        tx.execute(
            "INSERT INTO turns(id,chat,activity,configuration,at,status,context) VALUES(?1,?2,'Conversation','cfg',?3,'completed',?4)",
            params![id, format!("chat-{}", turn % 400), now - span + turn * (span / turns), context],
        )
        .unwrap();
        for request in 0..(4 + turn % 3) {
            measurements += 1;
            let scope = if request == 0 { "turn" } else { "request" };
            tx.execute(
                "INSERT INTO measurements(turn_id,source,model,role,scope,input,output) VALUES(?1,?2,'large','main',?3,?4,?5)",
                params![id, format!("source-{turn}-{request}"), scope, 1_000 + request, 100 + turn % 50],
            )
            .unwrap();
        }
    }
    tx.commit().unwrap();
    let since = now - 5 * 3_600_000;
    let time = |label: &str, run: &dyn Fn(&str) -> u64| {
        let started = std::time::Instant::now();
        let mut total = 0;
        for round in 0..10 {
            for harness in harnesses {
                total += run(harness) * u64::from(round == 0);
            }
        }
        let per_call = started.elapsed().as_secs_f64() * 1_000.0 / (10 * harnesses.len()) as f64;
        eprintln!("BENCH harness_tokens_since {label} turns={turns} measurements={measurements} per_call_ms={per_call:.3} total={total}");
        total
    };
    let old = time("old", &|harness| old_harness_tokens_since(&db, harness, since));
    let new = time("new", &|harness| store.harness_tokens_since(harness, since).unwrap());
    assert_eq!(old, new);
}
