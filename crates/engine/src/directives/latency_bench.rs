//! D-118 timing benchmark (section 6, test 3): the `ReviewDirectives`
//! commit and reply must stay fast as the ledger grows.
//!
//! Too noisy for every-commit CI, so it is `#[ignore]`d and run on the release
//! checklist, on a gated desktop slot, with the release-like profile:
//! `cargo nextest run -p mast-engine --cargo-profile installed --run-ignored only --no-capture -E 'test(directive_review_latency_budget)'`

use std::sync::Arc;
use std::time::{Duration, Instant};

use mast_proto::directives::{
    DirectiveDecision, DirectiveDecisionAction, DirectiveKind, DirectiveScope, ProposeDirectiveParams,
    ReviewDirectivesParams,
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

/// The D-118 budget for one review commit and its reply at "large".
const REVIEW_BUDGET: Duration = Duration::from_millis(50);
/// How much the cost of one single-row review may grow from "medium" to
/// "large" before the benchmark calls it superlinear.
const MAX_PER_ROW_GROWTH: f64 = 2.0;
/// Single-row reviews timed per size (the median counts).
const SINGLE_ROWS: usize = 10;

fn median(mut v: Vec<Duration>) -> Duration {
    v.sort();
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

/// One `ReviewDirectives` approval of `ids`: the commit and the reply.
fn review(r: &Rig, ids: &[String], op: &str) -> Duration {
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
    t.elapsed()
}

/// The median single-row review and one batch review of the rest, at one
/// ledger size.
fn measure(items: usize, approved: usize, pending: usize) -> (Duration, Duration, usize) {
    let r = rig(items, approved, pending);
    let single = median(
        (0..SINGLE_ROWS).map(|i| review(&r, std::slice::from_ref(&r.pending[i]), &format!("op-row-{i}"))).collect(),
    );
    let rest = &r.pending[SINGLE_ROWS..];
    let rest = &rest[..rest.len().min(64)];
    (single, review(&r, rest, "op-batch"), rest.len())
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "timing benchmark: run on the release checklist with --cargo-profile installed"]
async fn directive_review_latency_budget() {
    let (medium_single, medium_batch, medium_rows) = measure(400, 120, 40);
    let (large_single, large_batch, large_rows) = measure(2000, 400, 120);
    eprintln!("BENCH medium single={medium_single:?} batch({medium_rows})={medium_batch:?}");
    eprintln!("BENCH large single={large_single:?} batch({large_rows})={large_batch:?}");
    assert!(large_single <= REVIEW_BUDGET, "one-row review at large took {large_single:?}, budget {REVIEW_BUDGET:?}");
    assert!(
        large_batch <= REVIEW_BUDGET,
        "{large_rows}-row review at large took {large_batch:?}, budget {REVIEW_BUDGET:?}"
    );
    let growth = large_single.as_secs_f64() / medium_single.as_secs_f64().max(1e-6);
    assert!(
        growth <= MAX_PER_ROW_GROWTH,
        "one-row review grew {growth:.1}x from medium ({medium_single:?}) to large ({large_single:?})"
    );
}
