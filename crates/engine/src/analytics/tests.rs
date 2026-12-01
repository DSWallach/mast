use super::{bundle, export, report, schema::*};
use crate::token_usage::TokenUsage;
use mast_doc::registry::{REGISTRY_DOC_ID, RegistryDoc};
use mast_proto::{ComplexityTier, TaskClass, TaskDomain, TaskRole, token_usage::TokenUsageQuery};
use rusqlite::{Connection, params};
use std::{fs, path::Path};

const ITEM: &str = "local-item";
const CHAT: &str = "local-chat";
const SHA_A: &str = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
const SHA_B: &str = "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb";

fn build(version: &str) -> Build {
    Build {
        version: Some(version.into()),
        revision: Some("actual-revision".into()),
    }
}

fn evidence(code: &str, branch: &str, sha: &str) -> TaskEvidence {
    TaskEvidence {
        w_task: Some(code.into()),
        branch: Some(branch.into()),
        landing_sha: Some(sha.into()),
    }
}

fn class() -> ClassEvidence {
    ClassEvidence {
        class: TaskClass {
            role: TaskRole::Implementer,
            domain: TaskDomain::EngineConcurrencyState,
            complexity: ComplexityTier::Standard,
        },
        source: ClassSource::Recorded,
    }
}

fn snapshot(evidence: TaskEvidence, tokens: u64, version: &str) -> Snapshot {
    Snapshot {
        work_items: vec![WorkItem {
            id: ITEM.into(),
            parent_id: None,
            title: "Synthetic implementation".into(),
            status: ItemStatus::Done,
            evidence,
            class: Some(class()),
        }],
        chats: vec![Chat {
            id: CHAT.into(),
            item_id: Some(ITEM.into()),
            role: Some(TaskRole::Implementer),
            harness: Some("Codex".into()),
            model: None,
            effort: None,
            context_window: None,
            parent_id: None,
            successor_id: None,
        }],
        turns: vec![TurnMeasurement {
            turn_id: "local-turn".into(),
            chat_id: CHAT.into(),
            item_id: Some(ITEM.into()),
            at_ms: 1_700_000_000_000,
            harness: Some("Codex".into()),
            model: "synthetic-model".into(),
            measurement_role: "main".into(),
            scope: "turn".into(),
            input: tokens,
            output: 0,
            cache_read: None,
            cache_write: None,
            reasoning: None,
            build: build(version),
        }],
        ..Snapshot::default()
    }
}

fn write(dir: &Path, instance: &str, snapshot: Snapshot) {
    write_at(dir, instance, 0, snapshot);
}

fn write_at(dir: &Path, instance: &str, exported_at_ms: i64, snapshot: Snapshot) {
    export::write_snapshot(
        dir,
        instance,
        exported_at_ms,
        build("0.3.0"),
        SnapshotSource::LocalReadSnapshot,
        snapshot,
    )
    .unwrap();
}

#[test]
fn local_export_round_trip_matches_live_filter_and_excludes_unprojected_data() {
    let root = tempfile::tempdir().unwrap();
    let live = TokenUsage::open(root.path()).unwrap();
    let usage_path = root.path().join("token-usage.sqlite3");
    let db = Connection::open(&usage_path).unwrap();
    db.execute(
        "INSERT INTO turns VALUES('turn-one','chat-one','agent','config',1700000000000,'completed',?1)",
        [r#"{"build":"0.2.82","buildRevision":"unknown","workItemId":"item-one","harness":"Codex","credentialPath":"/private/canary/credential.json","peerToken":"peer-token-canary"}"#],
    )
    .unwrap();
    db.execute(
        "INSERT INTO turns VALUES('turn-two','chat-one','agent','config',1700000000001,'completed','{}')",
        [],
    )
    .unwrap();
    for (turn, source, model, role, scope, input, output) in [
        ("turn-one", "request", "model-a", "main", "request", 100, 10),
        (
            "turn-one",
            "request-child",
            "model-b",
            "subagent",
            "request",
            8,
            1,
        ),
        ("turn-one", "turn", "model-c", "main", "turn", 25, 5),
        ("turn-one", "legacy", "model-a", "main", "legacy", 200, 10),
        (
            "turn-one",
            "resume",
            "model-a",
            "main",
            "resumeBaseline",
            400,
            10,
        ),
        ("turn-two", "legacy", "model-a", "main", "legacy", 2, 1),
    ] {
        db.execute(
            "INSERT INTO measurements VALUES(?1,?2,?3,?4,?5,?6,?7,NULL,NULL,NULL)",
            params![turn, source, model, role, scope, input, output],
        )
        .unwrap();
    }
    let docs_path = root.path().join("docs.sqlite3");
    let docs = Connection::open(&docs_path).unwrap();
    docs.execute_batch("CREATE TABLE snapshots (doc_id TEXT PRIMARY KEY, bytes BLOB NOT NULL)")
        .unwrap();
    docs.execute(
        "INSERT INTO snapshots VALUES(?1,?2)",
        params![
            REGISTRY_DOC_ID,
            RegistryDoc::new("fixture-one").to_bytes().unwrap()
        ],
    )
    .unwrap();
    drop(docs);
    drop(db);
    let dest = root.path().join("bundle");
    let without_usage = root.path().join("without-usage");
    let absent_db = root.path().join("absent.sqlite3");
    export::export_local(
        &without_usage,
        "fixture-one",
        &docs_path,
        &absent_db,
        Some(vec![]),
    )
    .unwrap();
    let missing_snapshot = bundle::read(&without_usage).unwrap().snapshot;
    assert!(missing_snapshot.turns.is_empty());
    assert_eq!(
        missing_snapshot.gaps,
        [Gap {
            kind: GapKind::MissingUsage,
            subject_id: None
        }]
    );
    assert!(!absent_db.exists());
    export::export_local(&dest, "fixture-one", &docs_path, &usage_path, None).unwrap();
    let read = bundle::read(&dest).unwrap();
    assert_eq!(read.manifest.schema_version, 1);
    assert_eq!(read.manifest.counts.measurements, 3);
    assert!(
        read.snapshot
            .gaps
            .iter()
            .any(|g| g.kind == GapKind::OutcomeProjectionUnavailable)
    );
    let exported = read
        .snapshot
        .turns
        .iter()
        .map(|row| row.input + row.output)
        .sum::<u64>();
    let live = live.snapshot(&TokenUsageQuery::default()).unwrap();
    assert_eq!(exported, 42);
    assert_eq!(exported, live.total);
    assert_eq!(
        read.snapshot.turns[0].build.version.as_deref(),
        Some("0.2.82")
    );
    assert_eq!(
        read.snapshot.turns[0].build.revision.as_deref(),
        Some("unknown")
    );
    for entry in fs::read_dir(&dest).unwrap() {
        let contents = fs::read_to_string(entry.unwrap().path()).unwrap();
        assert!(!contents.contains("/private/canary"));
        assert!(!contents.contains("peer-token-canary"));
    }
    fs::write(dest.join("turns.csv"), "changed").unwrap();
    assert!(bundle::read(&dest).is_err());
}

#[test]
fn report_matches_evidenced_landing_and_keeps_colliding_local_ids_apart() {
    let root = tempfile::tempdir().unwrap();
    let a = root.path().join("one");
    let b = root.path().join("two");
    let c = root.path().join("three");
    let d = root.path().join("four");
    let shared = evidence("W5-T13", "work/task", SHA_A);
    let mut one = snapshot(shared.clone(), 5, "0.2.82");
    one.outcomes.push(OutcomeProjection {
        observation_id: "local-outcome".into(),
        item_id: Some(ITEM.into()),
        evidence: shared.clone(),
        class: Some(class()),
        role: Some(TaskRole::Implementer),
        build: build("0.2.82"),
        source: OutcomeSource::ReleaseHistory,
        accepted: None,
        landed: Some(true),
        review_rounds: Some(0),
        reopens: None,
        repair_rounds: None,
        integrated_green_ms: None,
        stronger_model_escalations: None,
        quota: None,
        cost_usd_micros: None,
    });
    let mut new_outcome = one.outcomes[0].clone();
    new_outcome.build = build("0.3.0");
    new_outcome.accepted = Some(true);
    new_outcome.landed = None;
    let mut newer = snapshot(shared.clone(), 11, "0.3.0");
    newer.outcomes.push(new_outcome);
    write(&d, "fourth-host", newer);
    write(&a, "first-host", one);
    let mut two = snapshot(shared, 7, "0.2.82");
    two.work_items[0].id = "second-host-item".into();
    two.chats[0].item_id = Some("second-host-item".into());
    two.turns[0].item_id = None;
    write(&b, "second-host", two);
    // Same local IDs, task code and branch, but different landed change.
    write(
        &c,
        "third-host",
        snapshot(evidence("W5-T13", "work/task", SHA_B), 28, "0.2.82"),
    );

    let report = report::compare_bundles(&[c.clone(), a.clone(), d.clone(), b.clone()]).unwrap();
    let reordered = report::compare_bundles(&[a, b, c, d]).unwrap();
    assert_eq!(
        serde_json::to_vec(&report).unwrap(),
        serde_json::to_vec(&reordered).unwrap()
    );
    assert_eq!(report.cohorts.len(), 2);
    let cohort = &report.cohorts[0];
    assert_eq!(cohort.version, "0.2.82");
    assert_eq!(cohort.completed_tasks, 2);
    assert_eq!(cohort.metrics["input_output_tokens"].samples, [12, 28]);
    assert_eq!(cohort.metrics["input_output_tokens"].median, 20.0);
    assert_eq!(cohort.metrics["review_rounds"].samples, [0]);
    assert_eq!(cohort.metrics["landed"].samples, [1]);
    assert!(!cohort.metrics.contains_key("accepted"));
    let newer = &report.cohorts[1];
    assert_eq!(newer.version, "0.3.0");
    assert_eq!(newer.completed_tasks, 1);
    assert_eq!(newer.metrics["input_output_tokens"].samples, [11]);
    assert_eq!(newer.metrics["accepted"].samples, [1]);
    assert!(!newer.metrics.contains_key("landed"));
    assert!(report.gaps.iter().any(|gap| {
        gap.kind == GapKind::MissingOutcome
            && gap
                .task
                .as_ref()
                .is_some_and(|key| key.landing_sha == SHA_B)
    }));
    assert!(
        report
            .gaps
            .iter()
            .any(|gap| gap.kind == GapKind::MissingPricing)
    );
}

#[test]
fn report_compares_same_instance_exports_without_recounting_turns_or_outcomes() {
    let root = tempfile::tempdir().unwrap();
    let baseline_dir = root.path().join("baseline");
    let later_dir = root.path().join("later");
    let task = evidence("W5-T13", "work/task", SHA_A);
    let mut baseline = snapshot(task.clone(), 5, "0.2.82");
    let mut child_measurement = baseline.turns[0].clone();
    child_measurement.measurement_role = "subagent".into();
    child_measurement.input = 2;
    baseline.turns.push(child_measurement);
    baseline.outcomes.push(OutcomeProjection {
        observation_id: "baseline-outcome".into(),
        item_id: Some(ITEM.into()),
        evidence: task,
        class: Some(class()),
        role: Some(TaskRole::Implementer),
        build: build("0.2.82"),
        source: OutcomeSource::ReleaseHistory,
        accepted: None,
        landed: Some(true),
        review_rounds: Some(0),
        reopens: None,
        repair_rounds: None,
        integrated_green_ms: None,
        stronger_model_escalations: None,
        quota: None,
        cost_usd_micros: None,
    });
    let mut later = baseline.clone();
    let mut baseline_only_turn = baseline.turns[0].clone();
    baseline_only_turn.turn_id = "baseline-only-turn".into();
    baseline_only_turn.input = 3;
    baseline.turns.push(baseline_only_turn);
    later.outcomes[0].review_rounds = Some(1);
    let mut later_turn = later.turns[0].clone();
    later_turn.turn_id = "later-turn".into();
    later_turn.input = 11;
    later_turn.build = build("0.3.0");
    later.turns.insert(0, later_turn);
    let mut later_outcome = later.outcomes[0].clone();
    later_outcome.observation_id = "later-outcome".into();
    later_outcome.build = build("0.3.0");
    later.outcomes.push(later_outcome);
    write_at(&baseline_dir, "instance", 1, baseline);
    write_at(&later_dir, "instance", 2, later);

    let report = report::compare_bundles(&[baseline_dir.clone(), later_dir.clone()]).unwrap();
    let reordered = report::compare_bundles(&[later_dir, baseline_dir]).unwrap();
    assert_eq!(
        serde_json::to_vec(&report).unwrap(),
        serde_json::to_vec(&reordered).unwrap()
    );
    assert_eq!(report.input_instances, 1);
    assert_eq!(report.cohorts.len(), 2);
    let baseline = &report.cohorts[0];
    assert_eq!(baseline.version, "0.2.82");
    assert_eq!(baseline.metrics["input_output_tokens"].samples, [10]);
    assert_eq!(baseline.metrics["review_rounds"].samples, [1]);
    let later = &report.cohorts[1];
    assert_eq!(later.version, "0.3.0");
    assert_eq!(later.metrics["input_output_tokens"].samples, [11]);
}

#[test]
fn projection_redacts_sensitive_text_and_refuses_overwrite() {
    let root = tempfile::tempdir().unwrap();
    let dest = root.path().join("bundle");
    let mut snapshot = snapshot(evidence("W5-T13", "work/task", SHA_A), 5, "0.2.82");
    snapshot.work_items[0].title = "Check /private/canary/.env".into();
    snapshot.chats[0].model = Some("sk-canary".into());
    snapshot.turns[0].build.revision = Some("~/.aws/credentials".into());
    write(&dest, "instance", snapshot.clone());
    let result = bundle::read(&dest).unwrap();
    assert_eq!(result.snapshot.work_items[0].title, "[redacted]");
    assert_eq!(
        result.snapshot.work_items[0].evidence.key().unwrap().branch,
        "work/task"
    );
    assert!(result.snapshot.chats[0].model.is_none());
    assert!(result.snapshot.turns[0].build.revision.is_none());
    assert!(
        export::write_snapshot(
            &dest,
            "instance",
            0,
            build("0.3.0"),
            SnapshotSource::LocalReadSnapshot,
            snapshot
        )
        .is_err()
    );
}

mod ledger_projection {
    use super::*;
    use crate::analytics::ledger::project;
    use crate::merge_queue::terminal::RetryCause;
    use crate::model_fit::{
        self, AcceptanceReceipt, LandingReceipt, Metered, ModelStats, RetryEvidence,
        TerminalMetering,
    };
    use serde_json::{Value, json};

    fn run(record: &str, kind: &str, item: &str, cost: Option<u64>) -> Value {
        json!({
            "record_id": record, "kind": kind, "work_item_id": item, "build": "0.3.0",
            "build_revision": "rev1", "launch_role": null, "task_role": "implementer",
            "estimated_cost_usd_micros": cost,
        })
    }

    fn attempt(id: &str, metering: TerminalMetering) -> model_fit::OutcomeProjection {
        model_fit::OutcomeProjection {
            attempt_id: id.into(),
            record_id: None,
            work_item_id: ITEM.into(),
            chat_id: CHAT.into(),
            branch: "work/task".into(),
            tested_sha: SHA_A.into(),
            accepted: None,
            landed_sha: None,
            terminal_outcome: "gate_failed".into(),
            attribution: "model".into(),
            scored_outcome_id: None,
            harness: None,
            model: None,
            effort: None,
            experiment_pinned: None,
            build: "0.3.0".into(),
            build_revision: "rev1".into(),
            metering,
        }
    }

    fn metered() -> TerminalMetering {
        TerminalMetering {
            operation_id: Metered::Known("operation".into()),
            ..Default::default()
        }
    }

    fn stats(runs: Vec<Value>, attempts: Vec<model_fit::OutcomeProjection>) -> ModelStats {
        ModelStats {
            ledger_available: true,
            runs,
            terminal_attempts: attempts,
            ..Default::default()
        }
    }

    fn only(stats: &ModelStats) -> OutcomeProjection {
        let mut rows = project(stats, "instance").outcomes;
        assert_eq!(rows.len(), 1, "{rows:?}");
        rows.remove(0)
    }

    #[test]
    fn cost_is_summed_once_per_record_per_role_and_never_partial() {
        let rows = project(
            &stats(
                vec![
                    run("a", "task", ITEM, Some(100)),
                    run("a", "task", ITEM, Some(100)),
                    run("b", "task", ITEM, Some(50)),
                    run("r", "review", ITEM, None),
                    run("c", "task", "other", Some(7)),
                    run("d", "task", "other", None),
                ],
                vec![],
            ),
            "instance",
        )
        .outcomes;
        let cost = |item: &str, role| {
            rows.iter()
                .find(|r| r.item_id.as_deref() == Some(item) && r.role == Some(role))
                .unwrap()
                .cost_usd_micros
        };
        assert_eq!(cost(ITEM, TaskRole::Implementer), Some(150));
        assert_eq!(cost(ITEM, TaskRole::Reviewer), None);
        assert_eq!(cost("other", TaskRole::Implementer), None);
        assert!(rows.iter().all(|r| r.source == OutcomeSource::Ledger));
        // One review run is one round, copied onto every role row of the task.
        assert!(rows.iter().filter(|r| r.item_id.as_deref() == Some(ITEM)).all(|r| r.review_rounds == Some(1)));
        assert!(rows.iter().filter(|r| r.item_id.as_deref() == Some("other")).all(|r| r.review_rounds.is_none()));
    }

    #[test]
    fn repair_rounds_need_metering_on_every_attempt_to_report_zero() {
        let retry = |cause| TerminalMetering {
            retry: Some(RetryEvidence {
                previous_attempt_id: "first".into(),
                cause,
            }),
            ..metered()
        };
        let repairs = |attempts| only(&stats(vec![], attempts)).repair_rounds;
        assert_eq!(repairs(vec![attempt("a", metered()), attempt("b", TerminalMetering::default())]), None);
        assert_eq!(repairs(vec![attempt("a", metered()), attempt("b", metered())]), Some(0));
        assert_eq!(repairs(vec![attempt("a", metered()), attempt("b", retry(RetryCause::GateFailure))]), Some(1));
        // An infrastructure retry is not a repair round.
        assert_eq!(repairs(vec![attempt("a", metered()), attempt("b", retry(RetryCause::Infrastructure))]), Some(0));
    }

    #[test]
    fn acceptance_and_landing_follow_receipts_and_conflicts_stay_unknown() {
        let landing = |sha: &str| TerminalMetering {
            landing_receipt: Some(LandingReceipt {
                sha: sha.into(),
                target_ref: "v0.3.0".into(),
                at_ms: 1,
            }),
            acceptance_receipt: Some(AcceptanceReceipt {
                review_record_id: "review".into(),
                reviewed_sha: SHA_A.into(),
                at_ms: 1,
            }),
            ..metered()
        };
        let landed = only(&stats(vec![], vec![attempt("a", landing(&SHA_A.to_uppercase()))]));
        assert_eq!((landed.accepted, landed.landed), (Some(true), Some(true)));
        assert_eq!(landed.evidence.landing_sha.as_deref(), Some(SHA_A));
        assert_eq!(landed.evidence.branch.as_deref(), Some("work/task"));
        assert_eq!(landed.review_rounds, Some(1));

        let split = stats(vec![], vec![attempt("a", landing(SHA_A)), attempt("b", landing(SHA_B))]);
        let conflict = only(&split);
        assert_eq!(conflict.landed, Some(true));
        assert!(conflict.evidence.landing_sha.is_none());
        assert_eq!(
            project(&split, "instance").gaps,
            vec![Gap { kind: GapKind::ConflictingOutcome, subject_id: Some(ITEM.into()) }]
        );
        assert!(project(&stats(vec![], vec![attempt("a", landing(SHA_A))]), "instance").gaps.is_empty());

        let rejected = model_fit::OutcomeProjection { accepted: Some(false), ..attempt("a", metered()) };
        let rejected = only(&stats(vec![], vec![rejected]));
        assert_eq!((rejected.accepted, rejected.landed), (Some(false), Some(false)));

        let undecided = only(&stats(vec![], vec![attempt("a", metered())]));
        assert_eq!((undecided.accepted, undecided.landed), (None, None));
        assert!(undecided.reopens.is_none() && undecided.integrated_green_ms.is_none());
        assert!(undecided.stronger_model_escalations.is_none() && undecided.quota.is_none());
    }

    #[test]
    fn a_missing_ledger_file_is_unavailable_and_reading_it_creates_nothing() {
        let root = tempfile::tempdir().unwrap();
        assert!(crate::analytics::ledger::read_ledger(root.path(), "instance").unwrap().is_none());
        assert!(!root.path().join("model-fit.sqlite3").exists());
        let ledger = model_fit::ModelFitLedger::open(root.path()).unwrap();
        drop(ledger);
        assert_eq!(
            crate::analytics::ledger::read_ledger(root.path(), "instance").unwrap(),
            Some(crate::analytics::ledger::Ledger::default())
        );
    }

    #[test]
    fn unknown_build_and_untyped_roles_stay_none_and_ids_are_instance_scoped() {
        let mut row = run("a", "task", ITEM, Some(1));
        row["build"] = "unknown".into();
        row["build_revision"] = "unknown".into();
        row["launch_role"] = "canary-role".into();
        let data = stats(vec![row], vec![]);
        let one = only(&data);
        assert_eq!(one.build, Build::default());
        // An unparseable launch role falls back to the recorded class role.
        assert_eq!(one.role, Some(TaskRole::Implementer));
        assert_eq!(one.observation_id, format!("ledger:instance:{ITEM}:unknown:implementer"));
        assert_eq!(project(&data, "instance"), project(&data, "instance"));
        assert_ne!(project(&data, "other").outcomes[0].observation_id, one.observation_id);
        let unsafe_item = stats(vec![run("a", "task", "../escape", Some(1))], vec![]);
        assert!(project(&unsafe_item, "instance").outcomes.is_empty());
    }

    #[test]
    fn two_branches_for_one_task_leave_the_branch_unknown_with_a_gap() {
        let other = model_fit::OutcomeProjection { branch: "work/other".into(), ..attempt("b", metered()) };
        let split = stats(vec![], vec![attempt("a", metered()), other]);
        assert!(only(&split).evidence.branch.is_none());
        assert_eq!(
            project(&split, "instance").gaps,
            vec![Gap { kind: GapKind::ConflictingOutcome, subject_id: Some(ITEM.into()) }]
        );
        let same = stats(vec![], vec![attempt("a", metered()), attempt("b", metered())]);
        assert_eq!(only(&same).evidence.branch.as_deref(), Some("work/task"));
        assert!(project(&same, "instance").gaps.is_empty());
    }

    #[test]
    fn a_missing_role_is_none_and_the_launch_role_beats_the_class_role() {
        let mut untyped = run("a", "task", ITEM, Some(1));
        untyped["task_role"] = Value::Null;
        let missing = only(&stats(vec![untyped], vec![]));
        assert_eq!(missing.role, None);
        assert!(missing.observation_id.ends_with(":unknown"), "{}", missing.observation_id);

        let mut launched = run("a", "task", ITEM, Some(1));
        launched["launch_role"] = "reviewer".into();
        let rows = project(&stats(vec![launched], vec![]), "instance").outcomes;
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].role, Some(TaskRole::Reviewer));
    }

    #[test]
    fn a_ledger_without_build_columns_gives_unknown_builds() {
        let mut old = run("a", "task", ITEM, Some(1));
        let fields = old.as_object_mut().unwrap();
        fields.remove("build");
        fields.remove("build_revision");
        let row = only(&stats(vec![old], vec![]));
        assert_eq!(row.build, Build::default());
        assert!(row.observation_id.contains(":unknown:"), "{}", row.observation_id);
    }

    #[test]
    fn versions_that_sanitize_alike_keep_distinct_ids() {
        let versioned = |record: &str, version: &str| {
            let mut row = run(record, "task", ITEM, Some(1));
            row["build"] = version.into();
            row
        };
        let both = stats(vec![versioned("a", "x+a"), versioned("b", "x_a")], vec![]);
        let rows = project(&both, "instance").outcomes;
        let ids: std::collections::BTreeSet<_> = rows.iter().map(|r| r.observation_id.as_str()).collect();
        assert_eq!((rows.len(), ids.len()), (2, 2), "{ids:?}");
        // A clean version is used as is.
        let clean = only(&stats(vec![versioned("a", "0.3.0")], vec![]));
        assert_eq!(clean.observation_id, format!("ledger:instance:{ITEM}:0.3.0:implementer"));
    }
}
