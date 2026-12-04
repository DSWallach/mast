//! D-118 timing probe (not for landing): times each engine step a directive
//! Approve / Accept all goes through, at two ledger sizes.
//! Run: cargo nextest run -p mast-engine --run-ignored only latency_probe --no-capture

use std::sync::Arc;
use std::time::Instant;

use mast_proto::directives::{
    CompareDirectiveSetsParams, DirectiveDecision, DirectiveDecisionAction, DirectiveKind, DirectiveScope,
    GetDirectiveSetParams, ListDirectivesParams, ProposeDirectiveParams, ReviewDirectivesParams,
};
use mast_proto::{
    CreateWorkItemParams, UpdateWorkItemParams, WorkItemChanges, WorkOutlineActor, WorkOutlineActorKind,
    WorkOutlineMutation, WorkOutlinePlacement,
};

use crate::WorkspaceHost;

const SPACE: &str = "sp-1";

fn actor(kind: WorkOutlineActorKind) -> WorkOutlineActor {
    WorkOutlineActor { kind, device_id: "dev-a".into(), chat_id: None, message_id: None }
}

fn ms(t: Instant) -> f64 {
    t.elapsed().as_secs_f64() * 1000.0
}

fn median(mut v: Vec<f64>) -> f64 {
    v.sort_by(|a, b| a.partial_cmp(b).unwrap());
    v[v.len() / 2]
}

struct Rig {
    _dir: tempfile::TempDir,
    host: WorkspaceHost,
    project: String,
    pending: Vec<String>,
}

fn rig(items: usize, approved: usize, pending: usize) -> Rig {
    let dir = tempfile::tempdir().unwrap();
    let host = WorkspaceHost::open(
        Arc::new(mast_sync::DocsStore::open(dir.path().join("store")).unwrap()),
        crate::workspace_host::WorkspaceHostConfig {
            device_id: "dev-a".into(),
            device_name: "Desktop".into(),
            platform: "linux".into(),
            org_id: "org".into(),
            user_id: "user".into(),
            edge: None,
        },
    )
    .unwrap();
    let path = dir.path().join("proj");
    std::fs::create_dir_all(&path).unwrap();
    host.create_space(SPACE, "dev-a", &path.to_string_lossy(), None, false).unwrap();
    let user = actor(WorkOutlineActorKind::User);
    let system = actor(WorkOutlineActorKind::System);
    let create = |title: String, parent: Option<String>, op: String| {
        host.work_outline_mutate(
            &WorkOutlineMutation::CreateWorkItem(CreateWorkItemParams {
                space_id: SPACE.into(),
                parent_work_item_id: parent,
                placement: WorkOutlinePlacement::Last,
                title,
                description: None,
                status: None,
                operation_id: op,
            }),
            &user,
            &[],
        )
        .unwrap()
        .work_item_id
        .unwrap()
    };
    let project = create("Alpha".into(), None, "op-project".into());
    host.work_outline_mutate(
        &WorkOutlineMutation::UpdateWorkItem(UpdateWorkItemParams {
            work_item_id: project.clone(),
            changes: WorkItemChanges { is_project: Some(true), ..Default::default() },
            operation_id: "op-mark".into(),
        }),
        &user,
        &[],
    )
    .unwrap();
    for i in 0..items {
        create(format!("Item {i}"), Some(project.clone()), format!("op-item-{i}"));
    }
    let propose = |i: usize, who: &WorkOutlineActor| {
        host.work_outline_mutate(
            &WorkOutlineMutation::ProposeDirective(Box::new(ProposeDirectiveParams {
                space_id: Some(SPACE.into()),
                scope: DirectiveScope::space_root(),
                kind: DirectiveKind::Decision,
                topic: format!("topic.{i}"),
                text: format!("Directive {i}: builds run on desktop slot {} with the gate passing and the target on /mnt", i % 5),
                source: (who.kind == WorkOutlineActorKind::System)
                    .then(|| mast_proto::directives::DirectiveSource::Import { locator: format!("probe:{i}") }),
                supersedes: Vec::new(),
                expires_when: None,
                rationale: None,
                overrides: None,
                operation_id: format!("op-d-{i}"),
            })),
            who,
            &[],
        )
        .unwrap()
        .directive_id
        .unwrap()
    };
    for i in 0..approved {
        propose(i, &user);
    }
    let pending = (approved..approved + pending).map(|i| propose(i, &system)).collect();
    Rig { _dir: dir, host, project, pending }
}

fn review(r: &Rig, ids: &[String], op: &str) -> f64 {
    let t = Instant::now();
    r.host
        .work_outline_mutate(
            &WorkOutlineMutation::ReviewDirectives(Box::new(ReviewDirectivesParams {
                space_id: SPACE.into(),
                project_item_id: Some(r.project.clone()),
                review_id: None,
                decisions: ids
                    .iter()
                    .map(|id| DirectiveDecision {
                        directive_id: id.clone(),
                        action: DirectiveDecisionAction::Approve,
                        text: None,
                        supersedes: None,
                        reason: None,
                        expires_at: None,
                    })
                    .collect(),
                accept_all: None,
                operation_id: op.into(),
            })),
            &actor(WorkOutlineActorKind::User),
            &[],
        )
        .unwrap();
    ms(t)
}

/// One reload as the UI store does it: ListDirectives (+ orphan marks and
/// conflict pairs), GetDirectiveSet, CompareDirectiveSets.
fn reload(r: &Rig, outline: &crate::work_outline::WorkOutlineService, now: i64) -> (f64, f64, f64, f64) {
    let t = Instant::now();
    let p = ListDirectivesParams {
        space_id: SPACE.into(),
        work_item_id: Some(r.project.clone()),
        status: Some("all".into()),
        topic: None,
    };
    let mut list = super::ledger::list(&r.host, &p, now).unwrap();
    super::ledger::mark_orphaned_copies(&r.host, &mut list.directives);
    let list_ms = ms(t);
    let t = Instant::now();
    let instructions = outline.snapshot(SPACE).instructions;
    let _pairs = super::import::conflict_pairs(&list.directives, &instructions);
    let conflicts_ms = ms(t);
    let t = Instant::now();
    super::ledger::get_set(
        &r.host,
        &GetDirectiveSetParams { space_id: SPACE.into(), project_item_id: Some(r.project.clone()), revision_id: None },
        now,
    )
    .unwrap();
    let set_ms = ms(t);
    let t = Instant::now();
    let _ = super::diff::compare(
        &r.host,
        &CompareDirectiveSetsParams {
            space_id: SPACE.into(),
            project_item_id: Some(r.project.clone()),
            base_revision_id: None,
            target_revision_id: None,
        },
        now,
    );
    (list_ms, conflicts_ms, set_ms, ms(t))
}

fn run(label: &str, items: usize, approved: usize, pending: usize) {
    let t = Instant::now();
    let r = rig(items, approved, pending);
    eprintln!("PROBE {label} setup items={items} approved={approved} pending={pending} ms={:.0}", ms(t));
    let outline = crate::work_outline::WorkOutlineService::new(r.host.clone());
    let now = chrono::Utc::now().timestamp_millis();

    // Card reconcile: first pass creates the card.
    let t = Instant::now();
    super::card::reconcile_card_space(&r.host, SPACE, now);
    eprintln!("PROBE {label} card_reconcile_create ms={:.1}", ms(t));

    // Single-step reads, median of 5.
    let mut views = Vec::new();
    let mut snap = Vec::new();
    let mut rl = Vec::new();
    for _ in 0..5 {
        let t = Instant::now();
        let _ = r.host.directive_views(SPACE, now);
        views.push(ms(t));
        let t = Instant::now();
        let _ = outline.snapshot(SPACE);
        snap.push(ms(t));
        rl.push(reload(&r, &outline, now));
    }
    eprintln!("PROBE {label} directive_views ms={:.1}", median(views));
    eprintln!("PROBE {label} outline_snapshot(materialize) ms={:.1}", median(snap));
    eprintln!(
        "PROBE {label} reload list={:.1} conflicts={:.1} get_set={:.1} compare={:.1}",
        median(rl.iter().map(|x| x.0).collect()),
        median(rl.iter().map(|x| x.1).collect()),
        median(rl.iter().map(|x| x.2).collect()),
        median(rl.iter().map(|x| x.3).collect())
    );

    // Approve one row.
    let one = review(&r, &r.pending[..1], "op-one");
    eprintln!("PROBE {label} review_one_row ms={one:.1}");
    let t = Instant::now();
    super::card::reconcile_card_space(&r.host, SPACE, now);
    eprintln!("PROBE {label} card_reconcile_after_one ms={:.1}", ms(t));

    // Accept all: half as one review (one commit), half as per-row commits.
    let rest = &r.pending[1..];
    let half = rest.len() / 2;
    let batch = review(&r, &rest[..half], "op-batch");
    eprintln!("PROBE {label} accept_all_one_commit rows={half} ms={batch:.1}");
    let t = Instant::now();
    for (i, id) in rest[half..].iter().enumerate() {
        review(&r, std::slice::from_ref(id), &format!("op-row-{i}"));
    }
    eprintln!("PROBE {label} accept_all_per_row_commits rows={} ms={:.1}", rest.len() - half, ms(t));
    let t = Instant::now();
    super::card::reconcile_card_space(&r.host, SPACE, now);
    eprintln!("PROBE {label} card_reconcile_resolve ms={:.1}", ms(t));
}

#[tokio::test(flavor = "multi_thread")]
#[ignore]
async fn latency_probe() {
    run("small", 50, 40, 10);
    run("medium", 400, 120, 40);
    run("large", 2000, 400, 120);
}
