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
