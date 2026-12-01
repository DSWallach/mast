//! `model_stats.recommendations`: budget, additivity, newer-ledger refusal and redaction.

use mast_engine::model_fit::{AttemptEnd, ModelFitLedger, RunRecord, RunUsage, read_model_stats};

const ROLES: [&str; 3] = ["worker", "reviewer", "verifier"];

fn run(index: usize, model: &str, role: &str) -> RunRecord {
    RunRecord {
        record_id: mast_proto::derive_id(&format!("run-{index}-{model}-{role}"), "model-fit-attempt"),
        work_item_id: format!("item-{index}"),
        chat_id: format!("chat-{index}-{model}-{role}"),
        parent_chat_id: Some("parent-chat-zz9".into()),
        at_start: 1_000 + index as i64,
        at_end: 2_000 + index as i64,
        task_class: mast_proto::TaskClass::default(),
        harness: "claudeCode".into(),
        model: Some(model.into()),
        version: None,
        effort: None,
        tier: None,
        context_window_tokens: Some(200_000),
        peak_context_tokens: Some(40_000),
        usage: Some(RunUsage {
            input: Some(1_000),
            output: Some(500),
            cache_read: None,
            cache_write: None,
            reasoning: None,
            turns: 3,
            tool_calls: 4,
        }),
        end: AttemptEnd::TerminalObserved,
        canary: false,
        experiment_pinned: false,
        link: None,
        launch_role: Some(role.into()),
    }
}

fn fixture(models: usize, runs_per: usize) -> tempfile::TempDir {
    let dir = tempfile::tempdir().unwrap();
    let ledger = ModelFitLedger::open(dir.path()).unwrap();
    let mut index = 0;
    for m in 0..models {
        for role in ROLES {
            for _ in 0..runs_per {
                let model = format!("vendor-model-with-a-rather-long-name-{m}");
                ledger.record_run(&run(index, &model, role)).unwrap();
                index += 1;
            }
        }
    }
    dir
}

#[test]
fn model_stats_recommendations_stay_under_budget() {
    let dir = fixture(40, 7);
    let stats = read_model_stats(dir.path()).unwrap();
    let section = serde_json::to_vec(&stats.recommendations).unwrap();
    assert!(section.len() <= 8 * 1024, "recommendations section is {} bytes", section.len());
    let mut roles: Vec<_> = stats
        .recommendations
        .recommendations
        .iter()
        .map(|r| serde_json::to_value(r.role).unwrap())
        .collect();
    let total = roles.len();
    roles.sort_by_key(ToString::to_string);
    roles.dedup();
    assert_eq!(roles.len(), total, "at most one entry per role");
}

#[test]
fn newer_ledger_is_an_error_not_empty() {
    let dir = fixture(1, 1);
    let db = rusqlite::Connection::open(dir.path().join("model-fit.sqlite3")).unwrap();
    db.pragma_update(None, "user_version", 99).unwrap();
    drop(db);
    let error = read_model_stats(dir.path()).unwrap_err();
    assert!(error.to_string().contains("newer Mast version"), "{error}");
}

#[test]
fn missing_ledger_reads_as_unavailable_with_no_recommendations() {
    let dir = tempfile::tempdir().unwrap();
    let stats = read_model_stats(dir.path()).unwrap();
    assert!(!stats.ledger_available);
    assert!(stats.recommendations.recommendations.is_empty());
}

#[test]
fn stats_new_fields_are_additive() {
    let dir = fixture(2, 2);
    let value = serde_json::to_value(read_model_stats(dir.path()).unwrap()).unwrap();
    for key in ["ledger_available", "runs", "roles", "terminal_attempts", "outcomes", "recommendations"] {
        assert!(value.get(key).is_some(), "{key} is still present");
    }
    // A reader of the older shape that names only the old keys still parses it.
    #[derive(serde::Deserialize)]
    #[allow(dead_code)]
    struct Old {
        ledger_available: bool,
        runs: Vec<serde_json::Value>,
        roles: Vec<serde_json::Value>,
        terminal_attempts: Vec<serde_json::Value>,
        outcomes: Vec<serde_json::Value>,
    }
    serde_json::from_value::<Old>(value.clone()).unwrap();
    for run in value["runs"].as_array().unwrap() {
        for key in ["model_version", "peak_context_tokens", "tier", "canary", "experiment_pinned"] {
            assert!(run.get(key).is_some(), "per-run {key} is present");
        }
    }
}

#[test]
fn recommendations_section_leaks_nothing() {
    let dir = fixture(3, 6);
    let stats = read_model_stats(dir.path()).unwrap();
    let text = serde_json::to_string(&stats.recommendations).unwrap();
    for forbidden in ["chat-", "item-", "parent-chat-zz9", "record_id", dir.path().to_str().unwrap()] {
        assert!(!text.contains(forbidden), "section leaks {forbidden}: {text}");
    }
}
