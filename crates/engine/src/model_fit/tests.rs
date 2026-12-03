use super::*;
use std::cell::Cell;
use std::collections::{BTreeSet, HashMap};
use std::rc::Rc;

const T0: i64 = 1_800_000_000_000;
const DAY: i64 = 24 * 60 * 60 * 1000;

fn ledger() -> (tempfile::TempDir, ModelFitLedger) {
    let dir = tempfile::tempdir().unwrap();
    let ledger = ModelFitLedger::open(dir.path()).unwrap();
    (dir, ledger)
}

fn class() -> TaskClass {
    TaskClass {
        role: TaskRole::Implementer,
        domain: TaskDomain::EngineConcurrencyState,
        complexity: ComplexityTier::Standard,
    }
}

fn model(name: &str) -> ModelKey {
    ModelKey::new("claudeCode", name)
}

fn outcome(id: &str, name: &str, tier: ModelTier, result: TaskResult) -> Outcome {
    Outcome {
        outcome_id: id.into(),
        task_id: format!("task-{id}"),
        task_class: class(),
        model: model(name),
        version: "1.0".into(),
        tier,
        result,
        canary: false,
        peak_context_tokens: Some(10_000),
        context_window_tokens: Some(200_000),
    }
}

const PASS: TaskResult = TaskResult::CleanPass;
const FAILED: TaskResult = TaskResult::Failed(FailureKind::GateCompileOrTestFail);

fn small(ledger: &ModelFitLedger, id: &str, name: &str, result: TaskResult, at: i64) -> Recorded {
    ledger
        .record(&outcome(id, name, ModelTier::Small, result), at)
        .unwrap()
}

fn fit(ledger: &ModelFitLedger, name: &str, at: i64) -> FitState {
    ledger.fit(&class(), &model(name), at).unwrap().unwrap()
}

/// Demote two Small models, which raises the floor to Medium until `T0 + 7d`.
fn raise_floor_to_medium(ledger: &ModelFitLedger) {
    for name in ["haiku", "flash"] {
        small(ledger, &format!("{name}-1"), name, FAILED, T0);
        small(ledger, &format!("{name}-2"), name, FAILED, T0);
    }
    assert_eq!(ledger.floor(&class()).unwrap().min_tier, ModelTier::Medium);
}

fn run(chat_id: &str, end: AttemptEnd) -> RunRecord {
    RunRecord {
        record_id: format!("attempt-{chat_id}"),
        work_item_id: "item".into(),
        chat_id: chat_id.into(),
        parent_chat_id: Some("parent".into()),
        at_start: T0,
        at_end: T0 + 1_000,
        task_class: class(),
        harness: "claudeCode".into(),
        model: Some("haiku".into()),
        version: Some("1.0".into()),
        effort: None,
        tier: Some(ModelTier::Small),
        context_window_tokens: Some(200_000),
        peak_context_tokens: Some(10_000),
        usage: Some(RunUsage {
            input: Some(700),
            turns: 1,
            ..Default::default()
        }),
        end,
        canary: false,
        experiment_pinned: false,
        link: None,
        launch_role: None,
    }
}

#[test]
fn run_records_upgrade_v1_and_keep_its_outcomes_and_floors() {
    let (root, old) = ledger();
    raise_floor_to_medium(&old);
    let previous_floor = old.floor(&class()).unwrap();
    drop(old);
    let db = rusqlite::Connection::open(root.path().join("model-fit.sqlite3")).unwrap();
    // Restore the v1 schema while keeping the fixture's real v1-format rows.
    db.execute_batch("DROP VIEW model_fit_runs; DROP TABLE run_usage_snapshots; DROP TABLE run_observations; DROP TABLE run_records; DROP TABLE run_terminal_attempts; ALTER TABLE model_outcomes DROP COLUMN build; ALTER TABLE model_outcomes DROP COLUMN build_revision; PRAGMA user_version=1;")
        .unwrap();
    let before = read_model_stats(root.path()).unwrap();
    assert_eq!(before.outcomes.len(), 4);
    assert_eq!(
        db.pragma_query_value(None, "user_version", |row| row.get::<_, i64>(0))
            .unwrap(),
        1
    );
    let upgraded = ModelFitLedger::open(root.path()).unwrap();
    assert_eq!(upgraded.outcome_count().unwrap(), 4);
    assert_eq!(upgraded.floor(&class()).unwrap(), previous_floor);
    let stats = read_model_stats(root.path()).unwrap();
    assert!(stats.outcomes.iter().all(|outcome| {
        outcome["build"] == "unknown" && outcome["build_revision"] == "unknown"
    }));
    let report = run("worker", AttemptEnd::Reported("abcdef0".into()));
    assert!(upgraded.record_run(&report).unwrap());
    assert_eq!(upgraded.outcome_count().unwrap(), 4);
    drop(upgraded);
    let reopened = ModelFitLedger::open(root.path()).unwrap();
    assert!(!reopened.record_run(&report).unwrap());
    assert!(
        reopened
            .record_run(&run("worker", AttemptEnd::VerifiedGate { attempt_id: "gate".into(), result: PASS }))
            .unwrap()
    );
    assert!(
        !reopened
            .record_run(&run("worker", AttemptEnd::VerifiedGate { attempt_id: "gate".into(), result: FAILED }))
            .unwrap()
    );
    assert_eq!(reopened.outcome_count().unwrap(), 5);
    assert_eq!(
        db.query_row("SELECT COUNT(*) FROM run_records", [], |row| row
            .get::<_, u32>(0))
            .unwrap(),
        1
    );
    assert_eq!(
        db.query_row("PRAGMA user_version", [], |row| row.get::<_, u32>(0))
            .unwrap(),
        6
    );
}

/// The runs view as schema v5 built it, before the launch role and price columns.
fn v5_view() -> String {
    super::runs::RUNS_VIEW.replace(
        "COALESCE(usage.est_cost_micros,run.est_cost_micros) AS est_cost_micros,\n            COALESCE(usage.price_version,run.price_version) AS price_version,\n            COALESCE(usage.price_fetched_ms,run.price_fetched_ms) AS price_fetched_ms,\n            run.launch_role,run.quota_used_pct_start",
        "run.est_cost_micros,run.quota_used_pct_start",
    )
}

/// Put a freshly created ledger back to the v5 shape, which tests then lower further.
fn downgrade_to_v5(db: &rusqlite::Connection) {
    db.execute_batch(&format!(
        "DROP VIEW model_fit_runs;
         ALTER TABLE run_records DROP COLUMN launch_role;
         ALTER TABLE run_records DROP COLUMN price_version;
         ALTER TABLE run_records DROP COLUMN price_fetched_ms;
         ALTER TABLE run_usage_snapshots DROP COLUMN est_cost_micros;
         ALTER TABLE run_usage_snapshots DROP COLUMN price_version;
         ALTER TABLE run_usage_snapshots DROP COLUMN price_fetched_ms;
         {}
         PRAGMA user_version=5;",
        v5_view()
    ))
    .unwrap();
}

#[test]
fn refuses_a_v7_model_fit_database() {
    let (root, ledger) = ledger();
    drop(ledger);
    let db = rusqlite::Connection::open(root.path().join("model-fit.sqlite3")).unwrap();
    db.pragma_update(None, "user_version", 7).unwrap();
    assert!(ModelFitLedger::open(root.path()).is_err());
    assert!(read_model_stats(root.path()).is_err());
    assert_eq!(
        db.query_row("PRAGMA user_version", [], |row| row.get::<_, u32>(0))
            .unwrap(),
        7
    );
}

#[test]
fn stats_report_launch_role_and_null_for_a_chat_with_none() {
    let (root, ledger) = ledger();
    let mut tagged = run("worker", AttemptEnd::Reported("0123456".into()));
    tagged.launch_role = Some("reviewer".into());
    assert!(ledger.record_run(&tagged).unwrap());
    assert!(ledger.record_run(&run("old", AttemptEnd::Reported("0123456".into()))).unwrap());
    let stats = read_model_stats(root.path()).unwrap();
    let role = |chat: &str| {
        stats
            .runs
            .iter()
            .find(|run| run["chat_id"] == chat)
            .map(|run| run["launch_role"].clone())
            .unwrap()
    };
    assert_eq!(role("worker"), "reviewer");
    assert!(role("old").is_null());
}

#[test]
fn read_only_stats_on_a_v5_ledger_leave_it_unupgraded_with_null_role_and_price() {
    let (root, old) = ledger();
    old.record_run(&run("worker", AttemptEnd::Reported("0123456".into()))).unwrap();
    drop(old);
    let db = rusqlite::Connection::open(root.path().join("model-fit.sqlite3")).unwrap();
    downgrade_to_v5(&db);
    let stats = read_model_stats(root.path()).unwrap();
    assert!(stats.runs[0]["launch_role"].is_null());
    assert!(stats.runs[0]["price_version"].is_null());
    assert!(stats.runs[0]["estimated_cost_usd_micros"].is_null());
    assert_eq!(stats.runs[0]["price_rate_date"], "unknown");
    assert_eq!(
        db.query_row("PRAGMA user_version", [], |row| row.get::<_, u32>(0)).unwrap(),
        5
    );
}

#[test]
fn run_records_upgrade_v2_preserves_runs_and_marks_unknown_build() {
    let (root, old) = ledger();
    old.record_run(&run("worker", AttemptEnd::Reported("0123456".into()))).unwrap();
    drop(old);
    let db = rusqlite::Connection::open(root.path().join("model-fit.sqlite3")).unwrap();
    downgrade_to_v5(&db);
    db.execute_batch(
        "DROP TABLE run_terminal_attempts;
         ALTER TABLE model_outcomes DROP COLUMN build;
         ALTER TABLE model_outcomes DROP COLUMN build_revision;
         ALTER TABLE run_records DROP COLUMN build;
         ALTER TABLE run_records DROP COLUMN build_revision;
         ALTER TABLE run_observations DROP COLUMN handoff_operation_id;
         PRAGMA user_version=2;",
    ).unwrap();
    let before = read_model_stats(root.path()).unwrap();
    assert_eq!(before.runs[0]["tested_sha"], "0123456");
    assert_eq!(before.runs[0]["build"], "unknown");
    assert_eq!(before.runs[0]["build_revision"], "unknown");
    assert_eq!(db.pragma_query_value(None, "user_version", |row| row.get::<_, u32>(0)).unwrap(), 2);
    let upgraded = ModelFitLedger::open(root.path()).unwrap();
    let after = read_model_stats(root.path()).unwrap();
    assert_eq!(before.runs, after.runs);
    assert!(
        !upgraded
            .record_run(&run("worker", AttemptEnd::Reported("0123456".into())))
            .unwrap()
    );
}

#[test]
fn terminal_metering_upgrade_v3_preserves_receipts_and_builds() {
    let (root, old) = ledger();
    drop(old);
    let db = rusqlite::Connection::open(root.path().join("model-fit.sqlite3")).unwrap();
    downgrade_to_v5(&db);
    db.execute_batch(
        "ALTER TABLE run_terminal_attempts DROP COLUMN metering;
         ALTER TABLE run_observations DROP COLUMN handoff_operation_id;
         INSERT INTO run_terminal_attempts(
            attempt_id,work_item_id,chat_id,project_id,space_id,at,branch,tested_sha,landed_sha,
            accepted,terminal_outcome,attribution,build,build_revision
         ) VALUES('attempt','item','chat','project','space',1,'branch','tested','landed',
                  1,'landed','success','0.3.0','original');
         PRAGMA user_version=3;",
    )
    .unwrap();
    let before = serde_json::to_value(read_model_stats(root.path()).unwrap()).unwrap();
    let row = &before["terminal_attempts"][0];
    assert_eq!(row["accepted"], true);
    assert_eq!(row["landed_sha"], "landed");
    assert_eq!(row["build_revision"], "original");
    assert_eq!(row["metering"]["operation_id"], "unknown");
    assert_eq!(row["metering"]["task_role"], "unknown");
    assert!(row["metering"]["landing_receipt"].is_null());
    assert_eq!(
        db.pragma_query_value(None, "user_version", |row| row.get::<_, i64>(0))
            .unwrap(),
        3
    );

    let upgraded = ModelFitLedger::open(root.path()).unwrap();
    let after = serde_json::to_value(read_model_stats(root.path()).unwrap()).unwrap();
    assert_eq!(before, after);
    assert_eq!(
        db.pragma_query_value(None, "user_version", |row| row.get::<_, i64>(0))
            .unwrap(),
        6
    );
    assert_eq!(upgraded.outcome_count().unwrap(), 0);
}

#[test]
fn upgrade_rebuilds_a_v3_runs_view_that_duplicates_gate_results() {
    let (root, ledger) = ledger();
    for (attempt_id, result) in [("failed", FAILED), ("passed", PASS)] {
        assert!(
            ledger
                .record_run(&run(
                    "worker",
                    AttemptEnd::VerifiedGate {
                        attempt_id: attempt_id.into(),
                        result,
                    }
                ))
                .unwrap()
        );
    }
    drop(ledger);
    let db = rusqlite::Connection::open(root.path().join("model-fit.sqlite3")).unwrap();
    downgrade_to_v5(&db);
    let view = v5_view();
    let (select, joins) = view
        .split_once("LEFT JOIN run_observations gate ON")
        .unwrap();
    let (_, tail) = joins
        .split_once("LEFT JOIN run_observations interrupted")
        .unwrap();
    // Restore the early v3 view, which joined every gate row to its run.
    db.execute_batch(&format!(
        "ALTER TABLE run_terminal_attempts DROP COLUMN metering;
         ALTER TABLE run_observations DROP COLUMN handoff_operation_id;
         DROP VIEW model_fit_runs;
         {select} LEFT JOIN run_observations gate ON gate.record_id=run.record_id AND gate.kind='gate'
         LEFT JOIN run_observations interrupted {tail}
         PRAGMA user_version=3;"
    )).unwrap();
    assert_eq!(read_model_stats(root.path()).unwrap().runs.len(), 2);
    let upgraded = ModelFitLedger::open(root.path()).unwrap();
    assert_eq!(read_model_stats(root.path()).unwrap().runs.len(), 1);
    assert_eq!(upgraded.outcome_count().unwrap(), 2);
}

#[test]
fn handoff_observation_upgrade_v4_is_keyed_by_source_and_successor() {
    let (root, original) = ledger();
    let mut source = run("source", AttemptEnd::Interrupted(None));
    source.link = Some(RunLink {
        kind: RunLinkKind::Handoff,
        successor_chat_id: "next".into(),
    });
    assert!(original.record_run(&source).unwrap());
    drop(original);
    let db = rusqlite::Connection::open(root.path().join("model-fit.sqlite3")).unwrap();
    downgrade_to_v5(&db);
    db.execute_batch(
        "ALTER TABLE run_observations DROP COLUMN handoff_operation_id;
         UPDATE run_observations SET kind='interrupted', observation_key='' WHERE kind='handoff';
         PRAGMA user_version=4;",
    )
    .unwrap();
    let ledger = ModelFitLedger::open(root.path()).unwrap();
    assert!(!ledger.record_run(&source).unwrap());
    source.link.as_mut().unwrap().successor_chat_id = "different".into();
    assert!(ledger.record_run(&source).unwrap());
    assert!(!ledger.record_run(&source).unwrap());
    let mut successors = db
        .prepare("SELECT observation_key FROM run_observations WHERE kind='handoff' ORDER BY observation_key")
        .unwrap();
    let rows: Vec<String> = successors
        .query_map([], |row| row.get(0))
        .unwrap()
        .collect::<Result<_, _>>()
        .unwrap();
    assert_eq!(rows, ["different", "next"]);
    assert_eq!(read_model_stats(root.path()).unwrap().runs.len(), 1);
    assert_eq!(ledger.outcome_count().unwrap(), 0);
}

#[test]
fn quota_fallback_links_to_a_pinned_successor_without_teaching_the_router() {
    let (root, ledger) = ledger();
    let mut first = run(
        "first",
        AttemptEnd::Interrupted(Some(TaskResult::Failed(FailureKind::QuotaOrRateLimit))),
    );
    first.link = Some(RunLink {
        kind: RunLinkKind::CreditFallback,
        successor_chat_id: "successor".into(),
    });
    let report = run("first", AttemptEnd::Reported("abcdef0".into()));
    assert!(ledger.record_run(&report).unwrap());
    let mut successor = run("successor", AttemptEnd::VerifiedGate { attempt_id: "gate".into(), result: PASS });
    successor.experiment_pinned = true;
    assert!(ledger.record_run(&successor).unwrap());
    // The child can report as soon as the successor has been launched.
    assert!(ledger.record_run(&first).unwrap());
    assert!(!ledger.record_run(&first).unwrap());
    assert_eq!(ledger.outcome_count().unwrap(), 0);

    let db = rusqlite::Connection::open(root.path().join("model-fit.sqlite3")).unwrap();
    let link: (String, String, String) = db
        .query_row(
            "SELECT first.link_kind, first.attribution, child.predecessor_record_id
         FROM model_fit_runs first JOIN model_fit_runs child ON child.chat_id=first.successor_chat_id",
            [],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
        )
        .unwrap();
    assert_eq!(
        link,
        ("credit_fallback".into(), "excluded".into(), first.record_id)
    );
}

#[test]
fn domain_comes_from_the_hardest_path() {
    for (paths, domain) in [
        (vec!["docs/internal/model-fit.md"], TaskDomain::DocsConfig),
        (vec!["README.md", "Cargo.toml"], TaskDomain::DocsConfig),
        (vec!["crates/ui/src/overview.rs"], TaskDomain::UiGpui),
        (vec!["crates/mcp/src/tools.rs"], TaskDomain::McpOrCli),
        (vec!["apps/mast/src/main.rs"], TaskDomain::McpOrCli),
        (vec!["apps/mast-gallery/src/main.rs"], TaskDomain::UiGpui),
        (
            vec!["crates/harness/src/acp.rs"],
            TaskDomain::HarnessProtocol,
        ),
        (vec!["crates/proto/**"], TaskDomain::ProtoOrDocSchema),
        (
            vec!["./crates/engine/src/model_fit/**", "docs/changelog.d/a.md"],
            TaskDomain::EngineConcurrencyState,
        ),
        (
            vec!["crates/ui/src/a.rs", "crates/proto/src/b.rs"],
            TaskDomain::ProtoOrDocSchema,
        ),
        (
            vec!["crates/syntax/src/lib.rs"],
            TaskDomain::MechanicalRefactor,
        ),
        (vec!["crates/enginex/a.rs"], TaskDomain::MechanicalRefactor),
        (vec![], TaskDomain::MechanicalRefactor),
        (vec!["**"], TaskDomain::EngineConcurrencyState),
        (vec!["crates/**"], TaskDomain::EngineConcurrencyState),
        (vec!["crates/*/src/**"], TaskDomain::EngineConcurrencyState),
        (
            vec!["crates/{ui,mcp}/**"],
            TaskDomain::EngineConcurrencyState,
        ),
        (vec!["crates/ui/**"], TaskDomain::UiGpui),
        (vec!["crates/ui*/**"], TaskDomain::UiGpui),
        (vec!["crates/pro*"], TaskDomain::ProtoOrDocSchema),
        (vec!["apps/**"], TaskDomain::UiGpui),
        (vec!["crates/syntax/**"], TaskDomain::MechanicalRefactor),
        (vec!["docs/**"], TaskDomain::DocsConfig),
        (vec!["**/*.md"], TaskDomain::DocsConfig),
    ] {
        assert_eq!(classify_domain(&paths), domain, "{paths:?}");
    }
    let class = task_class(TaskRole::DocWriter, ComplexityTier::Trivial, ["docs/a.md"]);
    assert_eq!(class.role, TaskRole::DocWriter);
    assert_eq!(class.domain, TaskDomain::DocsConfig);
    assert_eq!(class.complexity, ComplexityTier::Trivial);
}

#[test]
fn infrastructure_failures_never_count() {
    let (_dir, ledger) = ledger();
    let excluded = [
        FailureKind::QuotaOrRateLimit,
        FailureKind::AuthExpiry,
        FailureKind::DiskHold,
        FailureKind::PeerDisconnect,
    ];
    for (index, kind) in excluded.into_iter().cycle().take(12).enumerate() {
        let recorded = small(
            &ledger,
            &index.to_string(),
            "haiku",
            TaskResult::Failed(kind),
            T0,
        );
        assert_eq!(recorded.attribution, Attribution::Excluded);
        assert_eq!(recorded.demoted_until_ms, None);
    }
    assert_eq!(ledger.fit(&class(), &model("haiku"), T0).unwrap(), None);
    assert_eq!(ledger.outcome_count().unwrap(), 12);
}

#[test]
fn excluded_failure_does_not_break_a_failure_streak() {
    let (_dir, ledger) = ledger();
    small(&ledger, "1", "haiku", FAILED, T0);
    small(
        &ledger,
        "2",
        "haiku",
        TaskResult::Failed(FailureKind::AuthExpiry),
        T0,
    );
    assert!(
        small(&ledger, "3", "haiku", FAILED, T0)
            .demoted_until_ms
            .is_some()
    );
}

#[test]
fn context_overload_does_not_demote() {
    let (_dir, ledger) = ledger();
    for index in 0..6 {
        let mut overloaded = outcome(&index.to_string(), "haiku", ModelTier::Small, FAILED);
        overloaded.peak_context_tokens = Some(121_000);
        let recorded = ledger.record(&overloaded, T0).unwrap();
        assert_eq!(recorded.attribution, Attribution::ContextOverload);
        assert_eq!(recorded.demoted_until_ms, None);
    }
    assert_eq!(ledger.fit(&class(), &model("haiku"), T0).unwrap(), None);
}

#[test]
fn context_ceiling_depends_on_the_tier() {
    let at = |tier, peak| context_overloaded(tier, Some(peak), Some(100_000));
    for (tier, ceiling) in [
        (ModelTier::Small, 55_000),
        (ModelTier::Medium, 70_000),
        (ModelTier::Large, 78_000),
    ] {
        assert!(!at(tier, ceiling - 1), "{tier:?}");
        assert!(!at(tier, ceiling), "{tier:?}");
        assert!(at(tier, ceiling + 1), "{tier:?}");
    }
    assert!(!context_overloaded(ModelTier::Small, None, Some(100_000)));
    assert!(!context_overloaded(ModelTier::Small, Some(99_000), None));
    assert!(!context_overloaded(ModelTier::Small, Some(99_000), Some(0)));
}

#[test]
fn review_rejects_count_from_the_second_on_the_same_task() {
    let (_dir, ledger) = ledger();
    let reject = |id: &str, task: &str| {
        let mut rejected = outcome(
            id,
            "haiku",
            ModelTier::Small,
            TaskResult::Failed(FailureKind::SubstantiveReviewReject),
        );
        rejected.task_id = task.into();
        ledger.record(&rejected, T0).unwrap().attribution
    };
    assert_eq!(reject("1", "a"), Attribution::BelowThreshold);
    assert_eq!(reject("2", "b"), Attribution::BelowThreshold);
    assert_eq!(reject("3", "a"), Attribution::ReasoningInadequacy);
    assert_eq!(fit(&ledger, "haiku", T0).trials, 1);
}

#[test]
fn review_rejects_count_across_a_change_of_task_class() {
    let (_dir, ledger) = ledger();
    let mut reject = outcome(
        "1",
        "haiku",
        ModelTier::Small,
        TaskResult::Failed(FailureKind::SubstantiveReviewReject),
    );
    reject.task_id = "a".into();
    let first = ledger.record(&reject, T0).unwrap();
    assert_eq!(first.attribution, Attribution::BelowThreshold);
    // The fix touched the wire types, so the task is now classed differently.
    reject.outcome_id = "2".into();
    reject.task_class.domain = TaskDomain::ProtoOrDocSchema;
    let second = ledger.record(&reject, T0).unwrap();
    assert_eq!(second.attribution, Attribution::ReasoningInadequacy);
}

#[test]
fn a_failure_rate_just_under_the_threshold_does_not_demote() {
    // Passes, then failures that are never consecutive. The last failure takes
    // the rate to 0.3 + 0.7 * previous.
    let rate_after = |passes: usize| {
        let (_dir, ledger) = ledger();
        small(&ledger, "f0", "haiku", FAILED, T0);
        for index in 0..passes {
            small(&ledger, &format!("p{index}"), "haiku", PASS, T0);
        }
        let before = fit(&ledger, "haiku", T0);
        assert!(!before.is_demoted(T0));
        let last = small(&ledger, "f1", "haiku", FAILED, T0);
        (before, last, fit(&ledger, "haiku", T0))
    };
    // After three passes the rate is 0.2333; the failure makes it 0.4633.
    let (before, last, _) = rate_after(3);
    assert!((before.ewma_fail_rate - 0.7 / 3.0).abs() < 1e-9);
    assert!(last.demoted_until_ms.is_some());
    // A fourth pass leaves 0.1633; the failure makes it only 0.4143.
    let (before, last, after) = rate_after(4);
    assert!((before.ewma_fail_rate - 0.49 / 3.0).abs() < 1e-9);
    assert_eq!(last.demoted_until_ms, None);
    assert!((after.ewma_fail_rate - (0.3 + 0.7 * 0.49 / 3.0)).abs() < 1e-9);
}

#[test]
fn two_trials_are_too_few_to_demote_on_rate() {
    let (_dir, ledger) = ledger();
    small(&ledger, "1", "haiku", PASS, T0);
    let second = small(&ledger, "2", "haiku", FAILED, T0);
    assert_eq!(second.demoted_until_ms, None);
    let state = fit(&ledger, "haiku", T0);
    assert_eq!(state.trials, 2);
    assert_eq!(state.ewma_fail_rate, 0.5);
}

#[test]
fn old_failures_are_not_a_streak() {
    let (_dir, ledger) = ledger();
    small(&ledger, "1", "haiku", FAILED, T0);
    let later = T0 + 140 * DAY;
    assert_eq!(fit(&ledger, "haiku", later).trials, 0);
    assert_eq!(fit(&ledger, "haiku", later).consecutive_failures, 0);
    let second = small(&ledger, "2", "haiku", FAILED, later);
    assert_eq!(second.demoted_until_ms, None);
    let state = fit(&ledger, "haiku", later);
    assert_eq!((state.trials, state.consecutive_failures), (1, 1));
}

#[test]
fn a_streak_lasts_one_half_life() {
    let (_dir, ledger) = ledger();
    small(&ledger, "1", "haiku", FAILED, T0);
    let inside = small(&ledger, "2", "haiku", FAILED, T0 + 14 * DAY);
    assert!(inside.demoted_until_ms.is_some());
    small(&ledger, "3", "flash", FAILED, T0);
    let outside = small(&ledger, "4", "flash", FAILED, T0 + 14 * DAY + 1);
    assert_eq!(outside.demoted_until_ms, None);
}

#[test]
fn only_recent_trials_count_towards_the_rate_rule() {
    let (_dir, ledger) = ledger();
    // Never more than a half-life apart, so the history is never dropped whole.
    for index in 0..4 {
        small(&ledger, &format!("p{index}"), "haiku", PASS, T0);
    }
    small(&ledger, "p4", "haiku", PASS, T0 + 10 * DAY);
    small(&ledger, "f", "haiku", FAILED, T0 + 20 * DAY);
    assert_eq!(fit(&ledger, "haiku", T0 + 20 * DAY).trials, 2);
}

#[test]
fn late_results_during_a_demotion_are_not_evidence() {
    let (_dir, ledger) = ledger();
    small(&ledger, "1", "haiku", FAILED, T0);
    small(&ledger, "2", "haiku", FAILED, T0);
    for id in ["3", "4", "5"] {
        let late = small(&ledger, id, "haiku", FAILED, T0 + 6 * DAY);
        assert_eq!(late.demoted_until_ms, None);
    }
    let after = T0 + 7 * DAY;
    assert_eq!(
        small(&ledger, "6", "haiku", FAILED, after).demoted_until_ms,
        None
    );
    assert_eq!(fit(&ledger, "haiku", after).trials, 1);
}

#[test]
fn replaying_an_outcome_changes_nothing() {
    let (_dir, ledger) = ledger();
    small(&ledger, "1", "haiku", FAILED, T0);
    let replay = small(&ledger, "1", "haiku", FAILED, T0 + 1);
    assert!(replay.duplicate);
    assert_eq!(replay.attribution, Attribution::ReasoningInadequacy);
    assert_eq!(fit(&ledger, "haiku", T0).trials, 1);
    assert_eq!(ledger.outcome_count().unwrap(), 1);
}

#[test]
fn two_consecutive_failures_demote_and_repeats_double_to_thirty_days() {
    let (_dir, ledger) = ledger();
    let mut now = T0;
    for (round, days) in [7, 14, 28, 30, 30].into_iter().enumerate() {
        let first = small(&ledger, &format!("{round}-a"), "haiku", FAILED, now);
        assert_eq!(first.demoted_until_ms, None, "round {round}");
        let second = small(&ledger, &format!("{round}-b"), "haiku", FAILED, now);
        assert_eq!(second.demoted_until_ms, Some(now + days * DAY));
        assert!(fit(&ledger, "haiku", now).is_demoted(now + days * DAY - 1));
        assert!(!fit(&ledger, "haiku", now).is_demoted(now + days * DAY));
        now += days * DAY;
    }
}

#[test]
fn a_pass_breaks_the_failure_streak() {
    let (_dir, ledger) = ledger();
    small(&ledger, "1", "haiku", PASS, T0);
    small(&ledger, "2", "haiku", PASS, T0);
    small(&ledger, "3", "haiku", FAILED, T0);
    small(&ledger, "4", "haiku", PASS, T0);
    assert!(!fit(&ledger, "haiku", T0).is_demoted(T0));
}

#[test]
fn high_failure_rate_over_three_trials_demotes() {
    let (_dir, ledger) = ledger();
    small(&ledger, "1", "haiku", FAILED, T0);
    small(&ledger, "2", "haiku", PASS, T0);
    // 2 of 3 failed, never twice in a row.
    let third = small(&ledger, "3", "haiku", FAILED, T0);
    assert_eq!(third.demoted_until_ms, Some(T0 + 7 * DAY));
}

#[test]
fn low_failure_rate_does_not_demote() {
    let (_dir, ledger) = ledger();
    small(&ledger, "1", "haiku", PASS, T0);
    small(&ledger, "2", "haiku", PASS, T0);
    let third = small(&ledger, "3", "haiku", FAILED, T0);
    assert_eq!(third.demoted_until_ms, None);
    assert!((fit(&ledger, "haiku", T0).ewma_fail_rate - 1.0 / 3.0).abs() < 1e-9);
}

#[test]
fn two_demoted_models_raise_the_class_floor_only() {
    let (_dir, ledger) = ledger();
    small(&ledger, "1", "haiku", FAILED, T0);
    assert_eq!(
        small(&ledger, "2", "haiku", FAILED, T0).floor_moved_to,
        None
    );
    assert_eq!(ledger.floor(&class()).unwrap(), FloorState::default());
    small(&ledger, "3", "flash", FAILED, T0);
    assert_eq!(
        small(&ledger, "4", "flash", FAILED, T0).floor_moved_to,
        Some(ModelTier::Medium)
    );
    assert_eq!(
        ledger.floor(&class()).unwrap().cooldown_until_ms,
        T0 + 7 * DAY
    );
    let other = TaskClass {
        domain: TaskDomain::DocsConfig,
        ..class()
    };
    assert_eq!(ledger.floor(&other).unwrap(), FloorState::default());
}

#[test]
fn expired_demotions_do_not_raise_the_floor() {
    let (_dir, ledger) = ledger();
    small(&ledger, "1", "haiku", FAILED, T0);
    small(&ledger, "2", "haiku", FAILED, T0);
    small(&ledger, "3", "flash", FAILED, T0 + 8 * DAY);
    small(&ledger, "4", "flash", FAILED, T0 + 8 * DAY);
    assert_eq!(ledger.floor(&class()).unwrap().min_tier, ModelTier::Small);
}

#[test]
fn one_demotion_at_each_of_two_tiers_does_not_raise_the_floor() {
    let (_dir, ledger) = ledger();
    small(&ledger, "1", "haiku", FAILED, T0);
    small(&ledger, "2", "haiku", FAILED, T0);
    for id in ["3", "4"] {
        ledger
            .record(&outcome(id, "sonnet", ModelTier::Medium, FAILED), T0)
            .unwrap();
    }
    assert_eq!(ledger.floor(&class()).unwrap(), FloorState::default());
}

#[test]
fn two_demoted_medium_models_raise_the_floor_to_large() {
    let (_dir, ledger) = ledger();
    raise_floor_to_medium(&ledger);
    let mut moved = Vec::new();
    for name in ["sonnet", "codex"] {
        for attempt in ["1", "2"] {
            let id = format!("{name}-{attempt}");
            let failed = outcome(&id, name, ModelTier::Medium, FAILED);
            moved.extend(ledger.record(&failed, T0).unwrap().floor_moved_to);
        }
    }
    assert_eq!(moved, [ModelTier::Large]);
    assert_eq!(ledger.floor(&class()).unwrap().min_tier, ModelTier::Large);
}

#[test]
fn failure_rate_halves_every_fourteen_days() {
    let (_dir, ledger) = ledger();
    small(&ledger, "1", "haiku", FAILED, T0);
    assert_eq!(fit(&ledger, "haiku", T0).ewma_fail_rate, 1.0);
    assert!((fit(&ledger, "haiku", T0 + 14 * DAY).ewma_fail_rate - 0.5).abs() < 1e-9);
    assert!((fit(&ledger, "haiku", T0 + 28 * DAY).ewma_fail_rate - 0.25).abs() < 1e-9);
    // A clock that went backwards must not inflate the rate.
    assert_eq!(fit(&ledger, "haiku", T0 - DAY).ewma_fail_rate, 1.0);
}

#[test]
fn a_new_version_halves_evidence_and_remaining_demotion_once() {
    let (_dir, ledger) = ledger();
    for index in 0..4 {
        small(&ledger, &format!("p{index}"), "haiku", PASS, T0);
    }
    small(&ledger, "f", "haiku", FAILED, T0);
    small(&ledger, "x1", "flash", FAILED, T0);
    small(&ledger, "x2", "flash", FAILED, T0);

    assert!(!ledger.observe_version(&model("haiku"), "1.0", T0).unwrap());
    assert!(!ledger.observe_version(&model("haiku"), "", T0).unwrap());
    assert!(ledger.observe_version(&model("haiku"), "2.0", T0).unwrap());
    let haiku = fit(&ledger, "haiku", T0);
    assert_eq!(haiku.trials, 2);
    assert!((haiku.ewma_fail_rate - 0.15).abs() < 1e-9);
    assert_eq!(haiku.consecutive_failures, 0);
    // Going back and forth between known versions resets nothing more.
    assert!(!ledger.observe_version(&model("haiku"), "1.0", T0).unwrap());
    assert!(!ledger.observe_version(&model("haiku"), "2.0", T0).unwrap());
    assert_eq!(fit(&ledger, "haiku", T0), haiku);

    assert!(
        ledger
            .observe_version(&model("flash"), "2.0", T0 + DAY)
            .unwrap()
    );
    let flash = fit(&ledger, "flash", T0 + DAY);
    assert_eq!(flash.demoted_until_ms, T0 + 4 * DAY);
    assert_eq!(flash.demotion_level, 0);
}

#[test]
fn a_version_reset_shortens_the_floor_cooldown_with_the_demotions() {
    let (_dir, ledger) = ledger();
    raise_floor_to_medium(&ledger);
    let cooldown = || ledger.floor(&class()).unwrap().cooldown_until_ms;
    for name in ["haiku", "flash"] {
        ledger.observe_version(&model(name), "1.0", T0).unwrap();
    }
    let bumped = T0 + DAY;
    ledger
        .observe_version(&model("haiku"), "2.0", bumped)
        .unwrap();
    // The other raiser is still demoted until day 7.
    assert_eq!(cooldown(), T0 + 7 * DAY);
    ledger
        .observe_version(&model("flash"), "2.0", bumped)
        .unwrap();
    assert_eq!(cooldown(), T0 + 4 * DAY);
    assert_eq!(fit(&ledger, "haiku", bumped).demoted_until_ms, T0 + 4 * DAY);
    assert_eq!(ledger.floor(&class()).unwrap().min_tier, ModelTier::Medium);
}

#[test]
fn a_cooldown_with_no_running_demotion_left_ends_at_once() {
    let (_dir, ledger) = ledger();
    raise_floor_to_medium(&ledger);
    for name in ["haiku", "flash"] {
        ledger.observe_version(&model(name), "1.0", T0).unwrap();
    }
    // One millisecond of each demotion is left, and half of it rounds to none.
    let bumped = T0 + 7 * DAY - 1;
    for name in ["haiku", "flash"] {
        ledger.observe_version(&model(name), "2.0", bumped).unwrap();
    }
    assert_eq!(ledger.floor(&class()).unwrap().cooldown_until_ms, bumped);
}

fn canary(ledger: &ModelFitLedger, id: &str, result: TaskResult) -> Recorded {
    let mut probe = outcome(id, "mini", ModelTier::Small, result);
    probe.canary = true;
    ledger.record(&probe, T0 + 8 * DAY).unwrap()
}

#[test]
fn two_clean_canary_passes_lower_the_floor() {
    let (_dir, ledger) = ledger();
    raise_floor_to_medium(&ledger);
    assert_eq!(canary(&ledger, "c1", PASS).floor_moved_to, None);
    assert_eq!(ledger.floor(&class()).unwrap().canary_passes, 1);
    // An infrastructure failure says nothing either way.
    canary(&ledger, "c2", TaskResult::Failed(FailureKind::DiskHold));
    // A replay is not a second pass.
    canary(&ledger, "c1", PASS);
    assert_eq!(ledger.floor(&class()).unwrap().canary_passes, 1);
    assert_eq!(
        canary(&ledger, "c3", PASS).floor_moved_to,
        Some(ModelTier::Small)
    );
    let floor = ledger.floor(&class()).unwrap();
    assert_eq!(floor.min_tier, ModelTier::Small);
    assert_eq!(floor.canary_passes, 0);
}

#[test]
fn a_failed_canary_restarts_the_count() {
    let (_dir, ledger) = ledger();
    raise_floor_to_medium(&ledger);
    canary(&ledger, "c1", PASS);
    canary(&ledger, "c2", FAILED);
    canary(&ledger, "c3", PASS);
    let floor = ledger.floor(&class()).unwrap();
    assert_eq!(floor.min_tier, ModelTier::Medium);
    assert_eq!(floor.canary_passes, 1);
}

#[test]
fn a_canary_that_is_not_clean_restarts_the_count() {
    let overloaded = {
        let mut probe = outcome("bad", "mini", ModelTier::Small, FAILED);
        probe.peak_context_tokens = Some(150_000);
        (probe, Attribution::ContextOverload)
    };
    let first_reject = (
        outcome(
            "bad",
            "mini",
            ModelTier::Small,
            TaskResult::Failed(FailureKind::SubstantiveReviewReject),
        ),
        Attribution::BelowThreshold,
    );
    for (mut probe, attribution) in [overloaded, first_reject] {
        let (_dir, ledger) = ledger();
        raise_floor_to_medium(&ledger);
        canary(&ledger, "c1", PASS);
        probe.canary = true;
        let recorded = ledger.record(&probe, T0 + 8 * DAY).unwrap();
        assert_eq!(recorded.attribution, attribution);
        assert_eq!(ledger.floor(&class()).unwrap().canary_passes, 0);
        assert_eq!(canary(&ledger, "c2", PASS).floor_moved_to, None);
        assert_eq!(ledger.floor(&class()).unwrap().min_tier, ModelTier::Medium);
    }
}

#[test]
fn a_pass_after_a_review_reject_is_not_a_clean_canary() {
    let (_dir, ledger) = ledger();
    raise_floor_to_medium(&ledger);
    let at = T0 + 8 * DAY;
    let mut attempt = outcome(
        "reject",
        "mini",
        ModelTier::Small,
        TaskResult::Failed(FailureKind::SubstantiveReviewReject),
    );
    attempt.task_id = "a".into();
    ledger.record(&attempt, at).unwrap();
    canary(&ledger, "c1", PASS);
    attempt.outcome_id = "fixed".into();
    attempt.result = PASS;
    attempt.canary = true;
    assert_eq!(ledger.record(&attempt, at).unwrap().floor_moved_to, None);
    let floor = ledger.floor(&class()).unwrap();
    assert_eq!(
        (floor.min_tier, floor.canary_passes),
        (ModelTier::Medium, 0)
    );
}

#[test]
fn only_canaries_just_below_the_floor_count() {
    let (_dir, ledger) = ledger();
    raise_floor_to_medium(&ledger);
    // Ordinary passes, and probes at the floor's own tier, change nothing.
    small(&ledger, "p1", "mini", PASS, T0 + 8 * DAY);
    for id in ["c1", "c2"] {
        let mut probe = outcome(id, "sonnet", ModelTier::Medium, PASS);
        probe.canary = true;
        ledger.record(&probe, T0 + 8 * DAY).unwrap();
    }
    let floor = ledger.floor(&class()).unwrap();
    assert_eq!(floor.min_tier, ModelTier::Medium);
    assert_eq!(floor.canary_passes, 0);
}

#[test]
fn store_survives_reopen() {
    let (dir, first) = ledger();
    raise_floor_to_medium(&first);
    first.observe_version(&model("haiku"), "1.0", T0).unwrap();
    let haiku = fit(&first, "haiku", T0);
    let floor = first.floor(&class()).unwrap();
    drop(first);

    let reopened = ModelFitLedger::open(dir.path()).unwrap();
    assert_eq!(fit(&reopened, "haiku", T0), haiku);
    assert_eq!(reopened.floor(&class()).unwrap(), floor);
    assert_eq!(reopened.outcome_count().unwrap(), 4);
    assert!(small(&reopened, "haiku-1", "haiku", FAILED, T0).duplicate);
    assert!(
        reopened
            .observe_version(&model("haiku"), "2.0", T0)
            .unwrap()
    );
}

#[test]
fn a_newer_schema_is_refused() {
    let (dir, first) = ledger();
    drop(first);
    rusqlite::Connection::open(dir.path().join("model-fit.sqlite3"))
        .unwrap()
        .pragma_update(None, "user_version", 99)
        .unwrap();
    assert!(ModelFitLedger::open(dir.path()).is_err());
}

#[derive(Clone)]
struct TestClock(Rc<Cell<i64>>);
impl Clock for TestClock {
    fn now_ms(&self) -> i64 {
        self.0.get()
    }
}

/// Returns one fixed value and counts the rolls.
struct FixedRng(f64, Rc<Cell<u32>>);
impl UniformRng for FixedRng {
    fn next_unit(&mut self) -> f64 {
        self.1.set(self.1.get() + 1);
        self.0
    }
}

#[derive(Default)]
struct Quota {
    empty: BTreeSet<ModelKey>,
    used: HashMap<ModelKey, f64>,
    usage_unknown: bool,
}
impl Headroom for Quota {
    fn headroom(&self, model: &ModelKey) -> f64 {
        if self.empty.contains(model) { 0.0 } else { 1.0 }
    }
    fn used_of_cap(&self, model: &ModelKey) -> Option<f64> {
        (!self.usage_unknown).then(|| self.used.get(model).copied().unwrap_or(0.1))
    }
}

fn candidate(name: &str, tier: ModelTier, token_cost: u64) -> Candidate {
    Candidate {
        model: model(name),
        version: "1.0".into(),
        tier,
        token_cost,
        capabilities: BTreeSet::from(["tools".to_owned()]),
        context_window_tokens: 200_000,
    }
}

fn candidates() -> Vec<Candidate> {
    vec![
        candidate("opus", ModelTier::Large, 1),
        candidate("sonnet", ModelTier::Medium, 30),
        candidate("codex", ModelTier::Medium, 20),
        candidate("haiku", ModelTier::Small, 9),
        candidate("mini", ModelTier::Small, 10),
    ]
}

fn request() -> RouteRequest {
    RouteRequest {
        task_class: class(),
        packet_tokens: 3_000,
        required_capabilities: BTreeSet::from(["tools".to_owned()]),
        ..Default::default()
    }
}

struct Rig {
    _dir: tempfile::TempDir,
    router: ModelRouter<TestClock, FixedRng>,
    clock: Rc<Cell<i64>>,
    rolls: Rc<Cell<u32>>,
}

fn rig(roll: f64) -> Rig {
    let (dir, ledger) = ledger();
    let clock = Rc::new(Cell::new(T0));
    let rolls = Rc::new(Cell::new(0));
    Rig {
        _dir: dir,
        router: ModelRouter::with_sources(
            ledger,
            TestClock(clock.clone()),
            FixedRng(roll, rolls.clone()),
        ),
        clock,
        rolls,
    }
}

fn pick(rig: &mut Rig, request: &RouteRequest, quota: &Quota) -> Selection {
    rig.router.select(request, &candidates(), quota).unwrap()
}

#[test]
fn router_picks_the_cheapest_tier_then_cost_in_any_order() {
    let mut rig = rig(0.0);
    let chosen = pick(&mut rig, &request(), &Quota::default());
    assert_eq!(chosen.model, model("haiku"));
    assert_eq!(chosen.tier, ModelTier::Small);
    assert!(!chosen.canary);
    let mut reversed = candidates();
    reversed.reverse();
    assert_eq!(
        rig.router
            .select(&request(), &reversed, &Quota::default())
            .unwrap(),
        chosen
    );
    // The smallest floor has nothing below it to probe.
    assert_eq!(rig.rolls.get(), 0);
}

#[test]
fn router_breaks_a_price_tie_by_model_in_either_order() {
    let mut rig = rig(0.99);
    let mut offered = vec![
        candidate("zeta", ModelTier::Small, 5),
        candidate("alpha", ModelTier::Small, 5),
    ];
    for _ in 0..2 {
        let chosen = rig
            .router
            .select(&request(), &offered, &Quota::default())
            .unwrap();
        assert_eq!(chosen.model, model("alpha"));
        offered.reverse();
    }
}

#[test]
fn router_respects_headroom_capabilities_context_and_minimum_tier() {
    let mut rig = rig(0.99);
    let quota = Quota {
        empty: BTreeSet::from([model("haiku")]),
        ..Default::default()
    };
    assert_eq!(pick(&mut rig, &request(), &quota).model, model("mini"));

    let mut offered = candidates();
    offered[1].capabilities.insert("vision".into());
    let mut needs_vision = request();
    needs_vision.required_capabilities.insert("vision".into());
    let chosen = rig.router.select(&needs_vision, &offered, &quota).unwrap();
    assert_eq!(chosen.model, model("sonnet"));

    let mut offered = candidates();
    offered[3].context_window_tokens = 2_999;
    offered[4].context_window_tokens = 3_000;
    let chosen = rig
        .router
        .select(&request(), &offered, &Quota::default())
        .unwrap();
    assert_eq!(chosen.model, model("mini"));

    let swapped_up = RouteRequest {
        min_tier: Some(tier_above(ModelTier::Small)),
        ..request()
    };
    assert_eq!(
        pick(&mut rig, &swapped_up, &Quota::default()).model,
        model("codex")
    );
}

#[test]
fn router_reports_why_nothing_is_eligible() {
    let mut rig = rig(0.99);
    small(rig.router.ledger(), "1", "haiku", FAILED, T0);
    small(rig.router.ledger(), "2", "haiku", FAILED, T0);
    let offered = vec![
        candidate("haiku", ModelTier::Small, 1),
        candidate("mini", ModelTier::Small, 2),
    ];
    let quota = Quota {
        empty: BTreeSet::from([model("mini")]),
        ..Default::default()
    };
    let Err(RouteError::NoEligibleModel(rejected)) =
        rig.router.select(&request(), &offered, &quota)
    else {
        panic!("expected no eligible model");
    };
    assert_eq!(
        rejected.iter().map(|r| r.reason).collect::<Vec<_>>(),
        [
            Rejection::Demoted {
                until_ms: T0 + 7 * DAY
            },
            Rejection::NoHeadroom
        ]
    );
}

#[test]
fn router_skips_a_demoted_model_until_the_demotion_ends() {
    let mut rig = rig(0.99);
    small(rig.router.ledger(), "1", "haiku", FAILED, T0);
    small(rig.router.ledger(), "2", "haiku", FAILED, T0);
    assert_eq!(
        pick(&mut rig, &request(), &Quota::default()).model,
        model("mini")
    );
    rig.clock.set(T0 + 7 * DAY);
    assert_eq!(
        pick(&mut rig, &request(), &Quota::default()).model,
        model("haiku")
    );
}

#[test]
fn router_lifts_a_demotion_early_for_a_new_version() {
    let mut rig = rig(0.99);
    small(rig.router.ledger(), "1", "haiku", FAILED, T0);
    small(rig.router.ledger(), "2", "haiku", FAILED, T0);
    rig.clock.set(T0 + 4 * DAY);
    let mut offered = candidates();
    offered[3].version = "2.0".into();
    // 3 days remain, halved from the moment the version is seen.
    let chosen = rig.router.select(&request(), &offered, &Quota::default());
    assert_eq!(chosen.unwrap().model, model("mini"));
    rig.clock.set(T0 + 4 * DAY + 3 * DAY / 2);
    let chosen = rig.router.select(&request(), &offered, &Quota::default());
    assert_eq!(chosen.unwrap().model, model("haiku"));
}

#[test]
fn router_probes_below_the_floor_after_cooldown() {
    let mut rig = rig(0.099);
    raise_floor_to_medium(rig.router.ledger());

    let during = pick(&mut rig, &request(), &Quota::default());
    assert_eq!(during.model, model("codex"));
    assert_eq!(during.floor, ModelTier::Medium);
    assert!(!during.canary);
    assert_eq!(rig.rolls.get(), 0);

    rig.clock.set(T0 + 7 * DAY);
    let probe = pick(&mut rig, &request(), &Quota::default());
    // The cheapest Small model that is little used.
    assert_eq!(probe.model, model("haiku"));
    assert!(probe.canary);
    assert_eq!(probe.floor, ModelTier::Medium);
    assert_eq!(rig.rolls.get(), 1);

    let busy = Quota {
        used: HashMap::from([(model("haiku"), 0.5)]),
        ..Default::default()
    };
    assert_eq!(pick(&mut rig, &request(), &busy).model, model("mini"));
}

#[test]
fn router_does_not_probe_when_it_must_not() {
    let mut rig = rig(0.0);
    raise_floor_to_medium(rig.router.ledger());
    rig.clock.set(T0 + 7 * DAY);

    let critical = RouteRequest {
        critical: true,
        ..request()
    };
    let swapped_up = RouteRequest {
        min_tier: Some(ModelTier::Medium),
        ..request()
    };
    let unknown = Quota {
        usage_unknown: true,
        ..Default::default()
    };
    let busy = Quota {
        used: HashMap::from([(model("haiku"), 0.9), (model("mini"), 0.5)]),
        ..Default::default()
    };
    for (request, quota) in [
        (critical, Quota::default()),
        (swapped_up, Quota::default()),
        (request(), unknown),
        (request(), busy),
    ] {
        let chosen = pick(&mut rig, &request, &quota);
        assert_eq!(chosen.model, model("codex"));
        assert!(!chosen.canary);
    }
    assert_eq!(rig.rolls.get(), 0);
}

#[test]
fn a_roll_of_ten_percent_or_more_is_not_a_probe() {
    let mut rig = rig(0.10);
    raise_floor_to_medium(rig.router.ledger());
    rig.clock.set(T0 + 7 * DAY);
    assert!(!pick(&mut rig, &request(), &Quota::default()).canary);
    assert_eq!(rig.rolls.get(), 1);
}

#[test]
fn seeded_probes_are_deterministic_and_near_ten_percent() {
    let run = || {
        let (_dir, ledger) = ledger();
        raise_floor_to_medium(&ledger);
        let clock = TestClock(Rc::new(Cell::new(T0 + 7 * DAY)));
        let mut router = ModelRouter::with_sources(ledger, clock, SeededRng::new(7));
        (0..500)
            .map(|_| {
                router
                    .select(&request(), &candidates(), &Quota::default())
                    .unwrap()
                    .canary
            })
            .collect::<Vec<_>>()
    };
    let first = run();
    assert_eq!(first, run());
    let probes = first.iter().filter(|probe| **probe).count();
    assert!((25..=80).contains(&probes), "{probes} probes in 500");
}

/// Floor raised to Medium, cooldown over (so a canary would be eligible), and
/// `haiku` and `flash` demoted for the class.
fn canary_ready_rig() -> Rig {
    let mut rig = rig(0.0);
    raise_floor_to_medium(rig.router.ledger());
    rig.clock.set(T0 + 7 * DAY);
    rig
}

#[test]
fn item_pin_is_used_even_below_the_floor_demoted_or_without_headroom() {
    let mut rig = rig(0.0);
    raise_floor_to_medium(rig.router.ledger()); // haiku and flash demoted, floor Medium
    let quota = Quota {
        empty: BTreeSet::from([model("haiku")]),
        ..Default::default()
    };
    let pinned = RouteRequest {
        item_pin: Some(model("haiku")),
        ..request()
    };
    let chosen = pick(&mut rig, &pinned, &quota);
    assert_eq!(chosen.model, model("haiku"));
    assert!(chosen.pinned && !chosen.canary);
    assert_eq!(rig.rolls.get(), 0);
}

#[test]
fn item_pin_is_never_escalated_by_a_swap_or_a_raised_floor() {
    let mut rig = rig(0.0);
    raise_floor_to_medium(rig.router.ledger());
    let pinned = RouteRequest {
        item_pin: Some(model("mini")),
        min_tier: Some(ModelTier::Large),
        critical: true,
        ..request()
    };
    assert_eq!(
        pick(&mut rig, &pinned, &Quota::default()).model,
        model("mini")
    );
}

#[test]
fn item_pin_is_never_canaried_when_a_canary_would_be_eligible() {
    let mut rig = canary_ready_rig();
    let pinned = RouteRequest {
        item_pin: Some(model("codex")),
        ..request()
    };
    let chosen = pick(&mut rig, &pinned, &Quota::default());
    assert_eq!(chosen.model, model("codex"));
    assert!(!chosen.canary);
    assert_eq!(rig.rolls.get(), 0);
}

#[test]
fn project_pin_is_used_and_the_item_pin_wins_over_it() {
    let mut rig = rig(0.5);
    let project = RouteRequest {
        project_pin: Some(model("opus")),
        ..request()
    };
    let chosen = pick(&mut rig, &project, &Quota::default());
    assert_eq!(chosen.model, model("opus"));
    assert!(chosen.pinned);

    let both = RouteRequest {
        item_pin: Some(model("sonnet")),
        project_pin: Some(model("opus")),
        ..request()
    };
    assert_eq!(
        pick(&mut rig, &both, &Quota::default()).model,
        model("sonnet")
    );
}

#[test]
fn project_pin_is_never_demoted_or_canaried() {
    let mut rig = canary_ready_rig();
    let project = RouteRequest {
        project_pin: Some(model("not_a_candidate")),
        ..request()
    };
    // Not among the candidates: an error, never a substitute.
    let err = rig
        .router
        .select(&project, &candidates(), &Quota::default())
        .unwrap_err();
    assert!(matches!(err, RouteError::PinnedModelUnavailable(_)));

    let project = RouteRequest {
        project_pin: Some(model("haiku")),
        ..request()
    };
    let chosen = pick(&mut rig, &project, &Quota::default());
    assert_eq!(chosen.model, model("haiku"));
    assert!(!chosen.canary);
    assert_eq!(rig.rolls.get(), 0);
}

#[test]
fn pinned_selection_does_not_touch_the_ledger() {
    let mut rig = rig(0.0);
    let mut stale = candidates();
    stale[3].version = "2.0".into(); // haiku shows a new version
    let pinned = RouteRequest {
        item_pin: Some(model("opus")),
        ..request()
    };
    rig.router
        .ledger()
        .observe_version(&model("haiku"), "1.0", T0)
        .unwrap();
    let before = rig.router.ledger().floor(&class()).unwrap();
    rig.router
        .select(&pinned, &stale, &Quota::default())
        .unwrap();
    assert_eq!(rig.router.ledger().floor(&class()).unwrap(), before);
    // Pinned selection did not observe haiku's new version: that is still a
    // first sight, so it resets the model's evidence now.
    assert!(
        rig.router
            .ledger()
            .observe_version(&model("haiku"), "2.0", T0)
            .unwrap()
    );
}

#[test]
fn experiment_pinned_item_never_triggers_canary_or_model_change() {
    let mut rig = canary_ready_rig();
    // Everything that would move an ordinary item: a raised floor, an expired
    // cooldown with a canary candidate, a demotion of the pinned model, a
    // swap-up tier and an exhausted quota.
    let quota = Quota {
        empty: BTreeSet::from([model("flash")]),
        ..Default::default()
    };
    for pin in ["codex", "haiku", "mini"] {
        let experiment = RouteRequest {
            experiment_pinned: true,
            item_pin: Some(model(pin)),
            min_tier: Some(ModelTier::Large),
            ..request()
        };
        for _ in 0..20 {
            let chosen = pick(&mut rig, &experiment, &quota);
            assert_eq!(chosen.model, model(pin));
            assert!(chosen.pinned && !chosen.canary);
        }
    }
    assert_eq!(rig.rolls.get(), 0);

    // Pinned at project level only: same.
    let project = RouteRequest {
        experiment_pinned: true,
        project_pin: Some(model("codex")),
        ..request()
    };
    let chosen = pick(&mut rig, &project, &quota);
    assert_eq!(chosen.model, model("codex"));
    assert!(!chosen.canary);

    // Without a pin there is no model to hold fixed: refuse rather than route.
    let unpinned = RouteRequest {
        experiment_pinned: true,
        ..request()
    };
    let err = rig
        .router
        .select(&unpinned, &candidates(), &quota)
        .unwrap_err();
    assert!(matches!(err, RouteError::ExperimentWithoutPin));
    assert_eq!(rig.rolls.get(), 0);
}

mod cost {
    use super::*;
    use crate::pricing::{Fetched, PriceClock, PriceSource, PriceStore};
    use mast_proto::token_usage::{TokenCounts, UsageMeasurement};
    use mast_proto::{AgentEvent, HarnessId, RunRequest, SandboxLevel};
    use std::sync::Arc;

    struct At(i64);

    impl PriceClock for At {
        fn now_ms(&self) -> i64 {
            self.0
        }
    }

    struct Prices(String);

    impl PriceSource for Prices {
        fn fetch(&self) -> Fetched<'_> {
            Box::pin(async move { Ok(self.0.clone().into_bytes()) })
        }
    }

    fn list(input: &str) -> Prices {
        Prices(format!(
            r#"{{"claude-sonnet-4-5": {{"input_cost_per_token": {input}, "output_cost_per_token": 1.5e-5,
                "cache_read_input_token_cost": 3e-7, "cache_creation_input_token_cost": 3.75e-6}}}}"#
        ))
    }

    async fn priced_ledger() -> (tempfile::TempDir, ModelFitLedger, Arc<PriceStore>) {
        let (root, ledger) = ledger();
        let store = Arc::new(PriceStore::with_clock(root.path().join("pricing"), Arc::new(At(T0))));
        store.refresh(&list("3e-6")).await;
        ledger.set_price_store(store.clone());
        (root, ledger, store)
    }

    fn sonnet(chat: &str, usage: Option<RunUsage>) -> RunRecord {
        RunRecord {
            model: Some("claude-sonnet-4-5".into()),
            usage,
            ..run(chat, AttemptEnd::Reported("0123456".into()))
        }
    }

    fn full_usage() -> RunUsage {
        RunUsage {
            input: Some(1000),
            output: Some(200),
            cache_read: Some(4000),
            cache_write: Some(500),
            reasoning: Some(50),
            turns: 2,
            tool_calls: 1,
        }
    }

    #[tokio::test]
    async fn cost_is_stored_with_its_price_version_and_a_replay_keeps_it() {
        let (root, ledger, store) = priced_ledger().await;
        assert!(ledger.record_run(&sonnet("worker", Some(full_usage()))).unwrap());
        let version = store.snapshot().unwrap().version().to_owned();
        let read = || read_model_stats(root.path()).unwrap().runs[0].clone();
        let first = read();
        assert_eq!(first["estimated_cost_usd_micros"], 9_075);
        assert_eq!(first["price_version"], version.as_str());
        assert_eq!(first["price_rate_date"], "2027-01-15");
        // A refresh with new prices, then a replay of the same completion.
        store.refresh(&list("9e-6")).await;
        assert_ne!(store.snapshot().unwrap().version(), version);
        assert!(!ledger.record_run(&sonnet("worker", Some(full_usage()))).unwrap());
        assert_eq!(read(), first);
    }

    #[tokio::test]
    async fn unknown_model_no_prices_and_unmeasured_counts_leave_cost_empty() {
        let (root, ledger, _store) = priced_ledger().await;
        let unknown = RunRecord { model: Some("mystery".into()), ..sonnet("a", Some(full_usage())) };
        let partial = RunUsage { cache_write: None, ..full_usage() };
        let no_model = RunRecord { model: None, ..sonnet("c", Some(full_usage())) };
        for record in [unknown, sonnet("b", Some(partial)), no_model, sonnet("d", None)] {
            assert!(ledger.record_run(&record).unwrap());
        }
        let (bare_root, bare) = super::ledger();
        assert!(bare.record_run(&sonnet("e", Some(full_usage()))).unwrap());
        for stats in [read_model_stats(root.path()).unwrap(), read_model_stats(bare_root.path()).unwrap()] {
            for run in &stats.runs {
                assert!(run["estimated_cost_usd_micros"].is_null(), "{run}");
                assert!(run["price_version"].is_null());
                assert_eq!(run["price_rate_date"], "unknown");
            }
        }
    }

    #[tokio::test]
    async fn a_priced_model_with_zero_counts_costs_a_real_zero() {
        let (root, ledger, _store) = priced_ledger().await;
        let zero = RunUsage {
            input: Some(0),
            output: Some(0),
            cache_read: Some(0),
            cache_write: Some(0),
            ..full_usage()
        };
        assert!(ledger.record_run(&sonnet("worker", Some(zero))).unwrap());
        let stats = read_model_stats(root.path()).unwrap();
        assert_eq!(stats.runs[0]["estimated_cost_usd_micros"], 0);
        assert!(stats.runs[0]["price_version"].is_string());
    }

    #[tokio::test]
    async fn roles_split_runs_count_unpriced_apart_and_list_mixed_price_versions() {
        let (root, ledger, store) = priced_ledger().await;
        let tagged = |chat: &str, role: Option<&str>| RunRecord {
            launch_role: role.map(Into::into),
            ..sonnet(chat, Some(full_usage()))
        };
        assert!(ledger.record_run(&tagged("r1", Some("reviewer"))).unwrap());
        store.refresh(&list("9e-6")).await;
        assert!(ledger.record_run(&tagged("r2", Some("reviewer"))).unwrap());
        let unpriced = RunRecord { model: Some("mystery".into()), ..tagged("r3", Some("reviewer")) };
        assert!(ledger.record_run(&unpriced).unwrap());
        assert!(ledger.record_run(&tagged("n1", None)).unwrap());

        let roles = read_model_stats(root.path()).unwrap().roles;
        let by = |role: Option<&str>| {
            roles.iter().find(|r| r["launch_role"].as_str() == role).unwrap().clone()
        };
        let reviewer = by(Some("reviewer"));
        assert_eq!(reviewer["runs"], 3);
        assert_eq!(reviewer["priced_runs"], 2);
        assert_eq!(reviewer["unpriced_runs"], 1);
        assert_eq!(reviewer["input"], 3000);
        assert_eq!(reviewer["input_known_runs"], 3);
        assert_eq!(reviewer["price_versions"].as_array().unwrap().len(), 2);
        assert_eq!(reviewer["estimated_cost_usd_micros"], 9_075 + 15_075);
        let none = by(None);
        assert_eq!(none["runs"], 1);
        assert_eq!(none["unpriced_runs"], 0);
        assert_eq!(roles.len(), 2);
    }

    #[tokio::test]
    async fn analytics_export_succeeds_with_cost_and_role_populated_and_carries_none_of_it() {
        use crate::analytics::{bundle, export};
        use mast_doc::registry::{REGISTRY_DOC_ID, RegistryDoc};

        let (root, ledger, store) = priced_ledger().await;
        let record = RunRecord { launch_role: Some("canary-role".into()), ..sonnet("worker", Some(full_usage())) };
        assert!(ledger.record_run(&record).unwrap());
        let version = store.snapshot().unwrap().version().to_owned();

        let docs_path = root.path().join("docs.sqlite3");
        let docs = rusqlite::Connection::open(&docs_path).unwrap();
        docs.execute_batch("CREATE TABLE snapshots (doc_id TEXT PRIMARY KEY, bytes BLOB NOT NULL)").unwrap();
        docs.execute(
            "INSERT INTO snapshots VALUES(?1,?2)",
            rusqlite::params![REGISTRY_DOC_ID, RegistryDoc::new("fixture-one").to_bytes().unwrap()],
        )
        .unwrap();
        drop(docs);
        let dest = root.path().join("bundle");
        export::export_local(&dest, "fixture-one", &docs_path, &root.path().join("absent.sqlite3"), Some(vec![]))
            .unwrap();
        bundle::read(&dest).unwrap();
        for entry in std::fs::read_dir(&dest).unwrap() {
            let contents = std::fs::read_to_string(entry.unwrap().path()).unwrap();
            for secret in ["canary-role", "launch_role", "price_version", "est_cost", version.as_str()] {
                assert!(!contents.contains(secret), "{secret} leaked into the bundle");
            }
        }
    }

    fn request() -> RunRequest {
        RunRequest {
            origin: Default::default(),
            prompt: "test".into(),
            harness: Some(HarnessId::ClaudeCode),
            model: None,
            reasoning: None,
            model_options: Default::default(),
            cwd: "/test".into(),
            sandbox: SandboxLevel::ReadOnly,
            auto_approve: false,
            approval_rules: false,
            scheduled_task: None,
            scheduled_notion_writes: None,
            resume: None,
            fork_from: None,
            attachments: Vec::new(),
            worktree: None,
            instructions: None,
        }
    }

    #[tokio::test]
    async fn late_usage_is_priced_on_the_snapshot_row_and_never_refilled() {
        let (root, ledger, store) = priced_ledger().await;
        let now = chrono::Utc::now().timestamp_millis();
        let record = RunRecord {
            record_id: super::super::runs::attempt_id("late"),
            at_start: now - 60_000,
            at_end: now + 60_000,
            ..sonnet("late", None)
        };
        assert!(ledger.record_run(&record).unwrap());
        let usage = crate::token_usage::TokenUsage::open(root.path()).unwrap();
        usage.begin("late", "run", &request(), "Conversation");
        usage.observe(
            "late",
            &AgentEvent::UsageMeasurement {
                measurement: UsageMeasurement {
                    id: "result".into(),
                    model: Some("claude-sonnet-4-5".into()),
                    scope: "turnIncludingChildren".into(),
                    counts: TokenCounts {
                        input: 1000,
                        output: 200,
                        cache_read: Some(4000),
                        cache_write: Some(500),
                        reasoning: Some(50),
                    },
                },
            },
        );
        usage.observe(
            "late",
            &AgentEvent::Done {
                status: mast_proto::DoneStatus::Completed,
                result: None,
                error: None,
                session_id: None,
            },
        );
        settle_task_usage(&ledger, &usage, "late").unwrap();
        let version = store.snapshot().unwrap().version().to_owned();
        let after = read_model_stats(root.path()).unwrap().runs[0].clone();
        assert_eq!(after["estimated_cost_usd_micros"], 9_075, "{after}");
        assert_eq!(after["price_version"], version.as_str());
        // A refresh and a second settle change nothing.
        store.refresh(&list("9e-6")).await;
        settle_task_usage(&ledger, &usage, "late").unwrap();
        assert_eq!(read_model_stats(root.path()).unwrap().runs[0], after);
    }
}
