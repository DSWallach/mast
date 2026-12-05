use super::*;
use crate::work_outline::store::{fixture_ids::*, fixture_snapshot};
use mast_engine::quota_probes::ProviderHeadroom;
use mast_proto::{ScopedUsageWindow, StandingRole, UsageWindowScope};

fn lead(scope: &str, chat: Option<&str>) -> StandingRole {
    StandingRole {
        id: mast_proto::standing_role_id(StandingRoleKind::Lead, scope),
        role: StandingRoleKind::Lead,
        scope_item_id: scope.into(),
        current_chat_id: chat.map(str::to_owned),
        chain: chat.map(str::to_owned).into_iter().collect(),
        fallback_chain: Vec::new(),
        state: StandingRoleState::Idle,
        worker_model: None,
        read_only: None,
        disabled_at_ms: None,
    }
}

fn chat(id: &str, status: ChatIndicator, activity: i64) -> OutlineChat {
    OutlineChat {
        id: id.into(),
        space_id: Some("s".into()),
        parent_chat_id: None,
        title: format!("{id} title"),
        status,
        archived: false,
        stale: false,
        branch: None,
        harness: None,
        pr_number: None,
        visible: true,
        activity,
        tool_failures: None,
        launch_role: None,
    }
}

#[test]
fn leads_are_active_and_scoped_to_the_project_subtree() {
    let mut snapshot = fixture_snapshot("s");
    snapshot.standing_roles = vec![
        lead(API_AUTH, Some("c1")),
        lead(UI, Some("c2")),
        lead(API, None),
    ];
    let rows = lead_rows(&snapshot, API, &[], &[]);
    assert_eq!(rows.len(), 1, "UI is outside API; API's role has no chat");
    assert_eq!(rows[0].chat_id.as_deref(), Some("c1"));
    assert_eq!(rows[0].state, "in progress");
    assert_eq!(
        (
            rows[0].status,
            rows[0].chat_title.as_str(),
            rows[0].activity
        ),
        (Status::Idle, "", 0),
        "an unknown chat reads idle"
    );
}

#[test]
fn a_lead_counts_working_and_waiting_chats_below_its_item_but_not_its_own() {
    let mut snapshot = fixture_snapshot("s");
    snapshot.standing_roles = vec![lead(API, Some(CHAT_API))];
    let mut archived = chat(CHAT_GHOST, ChatIndicator::Working, 0);
    archived.archived = true;
    let chats = [
        chat(CHAT_API, ChatIndicator::Working, 42),
        chat(CHAT_AUTH, ChatIndicator::AwaitingInput, 0),
        chat(CHAT_UI, ChatIndicator::Working, 0),
        archived,
    ];
    let rows = lead_rows(&snapshot, LAUNCH, &[], &chats);
    assert_eq!(rows.len(), 1);
    let row = &rows[0];
    assert_eq!(
        (row.workers_working, row.workers_waiting),
        (0, 1),
        "own chat, UI's chat and archived chats are not workers"
    );
    assert_eq!((row.status, row.activity), (Status::Working, 42));
    assert_eq!(row.chat_title, format!("{CHAT_API} title"));
}

#[test]
fn a_blocked_digest_shows_blocked_with_its_blocker_count() {
    let mut snapshot = fixture_snapshot("s");
    snapshot.standing_roles = vec![lead(API_AUTH, Some("c1"))];
    let digest = LeadDigest {
        lead_item_id: API_AUTH.into(),
        status: LeadDigestStatus::Blocked,
        blockers: vec!["x".into(), "y".into()],
        ..LeadDigest::default()
    };
    let rows = lead_rows(&snapshot, API, &[digest], &[]);
    assert_eq!(
        (rows[0].state, rows[0].blockers, rows[0].status),
        ("blocked", 2, Status::Waiting)
    );
}

#[test]
fn a_lead_handing_off_follows_its_chat_even_with_a_blocked_digest() {
    let mut snapshot = fixture_snapshot("s");
    let mut role = lead(API, Some(CHAT_API));
    role.state = StandingRoleState::HandingOff;
    snapshot.standing_roles = vec![role];
    let digest = LeadDigest {
        lead_item_id: API.into(),
        status: LeadDigestStatus::Blocked,
        ..LeadDigest::default()
    };
    let chats = [chat(CHAT_API, ChatIndicator::Working, 0)];
    let rows = lead_rows(&snapshot, LAUNCH, &[digest], &chats);
    assert_eq!(
        (rows[0].state, rows[0].status),
        ("handing off", Status::Working)
    );
}

#[test]
fn doc_freshness_counts_each_status_and_lists_drift_first() {
    let row = |id: &str, status| LivingDocRow {
        doc_id: id.into(),
        drift_status: status,
        ..LivingDocRow::default()
    };
    let docs = doc_freshness(&[
        row("a", DocDriftStatus::Fresh),
        row("b", DocDriftStatus::OwedUpdate),
        row("c", DocDriftStatus::DriftDetected),
        row("d", DocDriftStatus::PendingReview),
    ]);
    assert_eq!(
        (docs.fresh, docs.owed, docs.drift, docs.review),
        (1, 1, 1, 1)
    );
    assert_eq!(
        docs.attention,
        [
            ("c".to_owned(), DocDriftStatus::DriftDetected),
            ("b".to_owned(), DocDriftStatus::OwedUpdate),
            ("d".to_owned(), DocDriftStatus::PendingReview),
        ]
    );
    assert_eq!(doc_display("repo:docs/a.md"), "docs/a.md");
    assert_eq!(doc_display("docs/a.md"), "docs/a.md");
}

fn window(label: &str, used: f32, credit: Option<f32>) -> ScopedUsageWindow {
    ScopedUsageWindow {
        label: label.into(),
        used_fraction: used,
        resets_at: None,
        scope: UsageWindowScope::AccountWide,
        credit_budget_fraction: credit,
        models: Vec::new(),
    }
}

#[test]
fn quota_row_uses_the_fullest_window_and_falls_back_to_the_estimate() {
    let headroom = QuotaHeadroom {
        providers: vec![
            ProviderHeadroom {
                harness: "codex".into(),
                windows: vec![window("5h", 0.2, None), window("Week", 0.1, Some(0.6))],
                ..Default::default()
            },
            ProviderHeadroom {
                harness: "antigravity".into(),
                estimated: Some(0.4),
                ..Default::default()
            },
            ProviderHeadroom {
                harness: "claude-code".into(),
                ..Default::default()
            },
        ],
    };
    let rows = quota_rows(&headroom);
    assert_eq!((rows[0].window.as_str(), rows[0].used), ("Week", 0.6));
    assert_eq!(
        rows[0]
            .windows
            .iter()
            .map(|w| w.label.as_str())
            .collect::<Vec<_>>(),
        ["Week", "5h"],
        "fullest first"
    );
    assert_eq!((rows[1].window.as_str(), rows[1].used), ("Estimated", 0.4));
    assert!(rows[2].window.is_empty());
    assert_eq!(
        quota_note(&rows[2]).as_deref(),
        Some("Claude: usage unavailable")
    );
    assert_eq!(quota_note(&rows[0]), None);
    assert_eq!(fullest_quota(&rows), Some(("Codex 60%".to_owned(), 0.6)));
}

#[test]
fn window_lengths_come_from_their_labels() {
    let hours = |label: &str| window_length(label).map(|d| d.num_hours());
    assert_eq!(hours("5h"), Some(5));
    assert_eq!(hours("Week"), Some(24 * 7));
    assert_eq!(hours("weekly (Opus)"), Some(24 * 7));
    assert_eq!(hours("Daily"), Some(24));
    assert_eq!(hours("7d"), Some(24 * 7));
    assert_eq!(hours("Monthly"), Some(24 * 30));
    assert_eq!(hours("Credits"), None);
}

#[test]
fn a_window_projects_whether_it_fills_before_it_resets() {
    let now = chrono::Utc::now();
    let row = |label: &str, used, resets_in_hours| QuotaWindowRow {
        label: label.into(),
        used,
        resets_at: Some(now + chrono::Duration::hours(resets_in_hours)),
    };
    // Half the 5 h window used in 1 h: full in 1 h more, 3 h before the reset.
    assert_eq!(
        window_projection("claude-code", &row("5h", 0.5, 4), now).as_deref(),
        Some("At this rate Claude's 5h window fills in 1 h, 3 h before it resets.")
    );
    // 20% used with half the week gone: ends near 40%.
    assert_eq!(
        window_projection("codex", &row("Week", 0.2, 84), now).as_deref(),
        Some("At this rate Codex's Week window ends near 40% when it resets in 3 d.")
    );
    assert_eq!(
        window_projection("codex", &row("5h", 0.5, 5), now),
        None,
        "too early to say"
    );
    assert_eq!(
        window_projection("codex", &row("Credits", 0.5, 5), now),
        None,
        "no length"
    );
    let unknown_reset = QuotaWindowRow {
        label: "5h".into(),
        used: 0.5,
        resets_at: None,
    };
    assert_eq!(window_projection("codex", &unknown_reset, now), None);
}

#[test]
fn matrix_rows_come_from_a_plan_with_requirements_only() {
    let plan = include_str!("../../../../docs/artifact-kit/plan-example.json");
    assert_eq!(
        matrix_rows(plan),
        None,
        "the example plan has no requirements"
    );
    assert_eq!(matrix_rows("not json"), None);
    let mut value: serde_json::Value = serde_json::from_str(plan).unwrap();
    for ticket in value["tickets"].as_array_mut().unwrap() {
        ticket["contextPacket"] = serde_json::json!({"tier": 2, "estimatedTokens": 4000});
    }
    let first = value["tickets"][0]["id"].as_str().unwrap().to_owned();
    let title = value["tickets"][0]["title"].as_str().unwrap().to_owned();
    value["requirements"] = serde_json::json!([
        {"id": "REQ-1", "text": "first", "tickets": [first], "acceptanceCommands": ["cargo test", "cargo clippy"], "docRequirements": ["docs/a.md"]}
    ]);
    let rows = matrix_rows(&value.to_string()).expect("a valid matrix");
    assert_eq!(rows.len(), 1);
    assert_eq!(
        (rows[0].req_id.as_str(), rows[0].text.as_str()),
        ("REQ-1", "first")
    );
    assert_eq!(
        (
            rows[0].tickets[0].id.as_str(),
            rows[0].tickets[0].title.as_str()
        ),
        (first.as_str(), title.as_str())
    );
    assert_eq!(rows[0].commands, ["cargo test", "cargo clippy"]);
    assert_eq!(rows[0].docs, ["docs/a.md"]);
    // An empty matrix does not validate, so it is not shown.
    value["requirements"] = serde_json::json!([]);
    assert_eq!(matrix_rows(&value.to_string()), None);
}

fn proof(id: &str, state: TicketState) -> TicketProof {
    TicketProof {
        id: id.into(),
        title: String::new(),
        state,
    }
}

fn matrix_row(id: &str, tickets: Vec<TicketProof>, commands: &[&str], docs: &[&str]) -> MatrixRow {
    MatrixRow {
        req_id: id.into(),
        text: format!("{id} text"),
        tickets,
        commands: commands.iter().map(|c| (*c).to_owned()).collect(),
        docs: docs.iter().map(|d| (*d).to_owned()).collect(),
    }
}

fn living(id: &str, status: DocDriftStatus, linked: &[&str]) -> LivingDocRow {
    LivingDocRow {
        doc_id: id.into(),
        drift_status: status,
        linked_req_ids: linked.iter().map(|r| (*r).to_owned()).collect(),
        ..LivingDocRow::default()
    }
}

#[test]
fn req_states_follow_gap_then_blocked_then_docs_owed() {
    let ok = || proof("T1", TicketState::Buildable);
    let rows = [
        matrix_row("REQ-1", vec![ok()], &["c"], &["docs/fresh.md"]),
        matrix_row("REQ-2", vec![ok()], &["c"], &["docs/owed.md"]),
        matrix_row(
            "REQ-3",
            vec![
                proof(
                    "T2",
                    TicketState::BlockedByQuestions(vec!["Q-1".into(), "Q-2".into()]),
                ),
                proof("T3", TicketState::BlockedByQuestions(vec!["Q-1".into()])),
            ],
            &["c"],
            &["docs/fresh.md"],
        ),
        matrix_row("REQ-4", vec![ok()], &[], &["docs/fresh.md"]),
        matrix_row(
            "REQ-5",
            vec![proof("T9", TicketState::NotInPlan)],
            &["c"],
            &["docs/fresh.md"],
        ),
        matrix_row("REQ-6", vec![ok()], &["c"], &["docs/drift.md"]),
        matrix_row(
            "REQ-7",
            vec![proof(
                "T2",
                TicketState::BlockedByQuestions(vec!["Q-3".into()]),
            )],
            &["c"],
            &["docs/drift.md"],
        ),
    ];
    let docs = [
        living("repo:docs/fresh.md", DocDriftStatus::Fresh, &[]),
        living("repo:docs/owed.md", DocDriftStatus::OwedUpdate, &[]),
        living("repo:docs/drift.md", DocDriftStatus::DriftDetected, &[]),
    ];
    let reqs = req_rows(&rows, Some(&docs));
    let states: Vec<_> = reqs.iter().map(|r| r.state).collect();
    use ReqState::*;
    assert_eq!(states, [Traced, DocsOwed, Blocked, Gap, Gap, Gap, Gap]);
    assert_eq!(
        reqs[2].questions,
        ["Q-1", "Q-2"],
        "questions are de-duplicated in order"
    );
    assert_eq!(reqs[3].reasons, ["maps to no acceptance command"]);
    assert_eq!(reqs[4].reasons, ["T9 is not in the plan"]);
    assert_eq!(reqs[5].reasons, ["docs/drift.md drifted"]);
    assert_eq!(
        reqs[6].questions,
        ["Q-3"],
        "a gap keeps its blocking questions"
    );
    assert!(
        MatrixFilter::Gaps.matches(&reqs[6]) && !MatrixFilter::Blocked.matches(&reqs[6]),
        "a gap that is also blocked counts once, under Gaps, as the header does"
    );
    assert_eq!(
        reqs[1].docs[0].status,
        Some(DocDriftStatus::OwedUpdate),
        "matched by path under the prefix"
    );
}

#[test]
fn a_req_without_the_docs_read_is_not_read_never_traced() {
    let reqs = req_rows(
        &[matrix_row(
            "REQ-1",
            vec![proof("T1", TicketState::Buildable)],
            &["c"],
            &["docs/a.md"],
        )],
        None,
    );
    assert_eq!(
        reqs[0].docs,
        [DocProof {
            doc: "docs/a.md".into(),
            status: None
        }]
    );
    assert_eq!(reqs[0].state, ReqState::DocsNotRead);
    assert!(!reqs[0].docs_read);
    assert_eq!(reqs[0].reasons, ["doc status not read"]);
    let empty = req_rows(&[matrix_row("REQ-2", Vec::new(), &[], &[])], None);
    assert_eq!(empty[0].state, ReqState::Gap);
    assert_eq!(
        empty[0].reasons,
        [
            "maps to no ticket",
            "maps to no acceptance command",
            "maps to no doc"
        ]
    );
}

#[test]
fn a_living_doc_that_links_a_req_joins_its_docs() {
    let rows = [matrix_row(
        "REQ-1",
        vec![proof("T1", TicketState::Buildable)],
        &["c"],
        &[],
    )];
    let docs = [
        living(
            "repo:docs/linked.md",
            DocDriftStatus::OwedUpdate,
            &["REQ-1"],
        ),
        living("repo:docs/other.md", DocDriftStatus::Fresh, &["REQ-2"]),
    ];
    let reqs = req_rows(&rows, Some(&docs));
    assert_eq!(
        reqs[0].docs,
        [DocProof {
            doc: "docs/linked.md".into(),
            status: Some(DocDriftStatus::OwedUpdate)
        }]
    );
    assert_eq!(
        reqs[0].state,
        ReqState::DocsOwed,
        "the linked doc counts as the REQ's doc proof"
    );
}

#[test]
fn filters_count_their_rows_and_compact_drops_the_secondary_ones() {
    let rows = [
        matrix_row(
            "REQ-1",
            vec![proof("T1", TicketState::Buildable)],
            &["c"],
            &["a.md"],
        ),
        matrix_row(
            "REQ-2",
            vec![proof(
                "T2",
                TicketState::BlockedByQuestions(vec!["Q-1".into()]),
            )],
            &["c"],
            &["a.md"],
        ),
        matrix_row("REQ-3", Vec::new(), &["c"], &["owed.md"]),
        matrix_row(
            "REQ-4",
            vec![proof("T4", TicketState::Buildable)],
            &["c"],
            &["owed.md"],
        ),
        matrix_row(
            "REQ-5",
            vec![proof(
                "T5",
                TicketState::BlockedByQuestions(vec!["Q-2".into()]),
            )],
            &["c"],
            &["owed.md"],
        ),
    ];
    let docs = [
        living("a.md", DocDriftStatus::Fresh, &[]),
        living("owed.md", DocDriftStatus::OwedUpdate, &[]),
    ];
    let reqs = req_rows(&rows, Some(&docs));
    let counts: Vec<_> = MatrixFilter::ALL
        .iter()
        .map(|f| filter_count(&reqs, *f))
        .collect();
    assert_eq!(counts, [5, 1, 2, 1]);
    let header = ReqCounts::of(&reqs);
    assert_eq!(
        header,
        ReqCounts {
            traced: 1,
            docs_owed: 1,
            blocked: 2,
            gap: 1,
            docs_not_read: 0
        }
    );
    assert_eq!(
        [
            filter_count(&reqs, MatrixFilter::Gaps),
            filter_count(&reqs, MatrixFilter::Blocked),
            filter_count(&reqs, MatrixFilter::DocsOwed),
        ],
        [header.gap, header.blocked, header.docs_owed],
        "the chips count what the header and the bar count"
    );
    let primary: Vec<_> = MatrixFilter::ALL
        .iter()
        .filter(|f| !f.secondary())
        .map(|f| f.label())
        .collect();
    assert_eq!(primary, ["All", "Gaps"]);
    assert_eq!(MatrixFilter::Gaps.selector(), "swarm-filter-gaps");
}

#[test]
fn a_secondary_filter_is_dropped_in_compact_not_hidden() {
    for filter in [MatrixFilter::Blocked, MatrixFilter::DocsOwed] {
        assert_eq!(filter.effective(true), filter);
        assert_eq!(
            filter.effective(false),
            MatrixFilter::All,
            "Compact has no {} chip, so it shows every row",
            filter.label()
        );
    }
    for filter in [MatrixFilter::All, MatrixFilter::Gaps] {
        assert_eq!(filter.effective(false), filter);
    }
}

#[test]
fn compact_shows_eight_rows_until_show_all() {
    let rows: Vec<_> = (1..=11)
        .map(|n| {
            matrix_row(
                &format!("REQ-{n}"),
                if n % 2 == 0 {
                    Vec::new()
                } else {
                    vec![proof("T1", TicketState::Buildable)]
                },
                &["c"],
                &["a.md"],
            )
        })
        .collect();
    let docs = [living("a.md", DocDriftStatus::Fresh, &[])];
    let reqs = req_rows(&rows, Some(&docs));
    let ids = |page: &[&ReqRow]| page.iter().map(|r| r.req_id.clone()).collect::<Vec<_>>();

    let (page, total) = matrix_page(&reqs, MatrixFilter::All, true, false);
    assert_eq!((page.len(), total), (COMPACT_MATRIX_ROWS, 11));
    assert_eq!(ids(&page)[..2], ["REQ-1", "REQ-2"]);

    let (page, total) = matrix_page(&reqs, MatrixFilter::All, true, true);
    assert_eq!((page.len(), total), (11, 11), "Show all lifts the limit");

    let (page, total) = matrix_page(&reqs, MatrixFilter::All, false, false);
    assert_eq!(
        (page.len(), total),
        (11, 11),
        "Minimal and Guided show every row"
    );

    let (page, total) = matrix_page(&reqs, MatrixFilter::Gaps, true, false);
    assert_eq!(
        (page.len(), total),
        (5, 5),
        "the limit applies after the filter"
    );
    assert_eq!(ids(&page), ["REQ-2", "REQ-4", "REQ-6", "REQ-8", "REQ-10"]);
}

#[test]
fn while_the_docs_load_or_fail_no_req_reads_traced() {
    let rows = vec![
        matrix_row(
            "REQ-1",
            vec![proof("T1", TicketState::Buildable)],
            &["c"],
            &["a.md"],
        ),
        matrix_row(
            "REQ-2",
            vec![proof("T2", TicketState::Buildable)],
            &["c"],
            &["drift.md"],
        ),
    ];
    let docs = vec![
        living("a.md", DocDriftStatus::Fresh, &[]),
        living("drift.md", DocDriftStatus::DriftDetected, &[]),
    ];
    for (load, note) in [
        (Load::Loading, Some("Reading doc freshness")),
        (Load::Failed, Some("Doc freshness unavailable")),
    ] {
        let mut swarm = SwarmState {
            matrix: MatrixState::Ready(rows.clone()),
            docs: load.clone(),
            ..SwarmState::default()
        };
        swarm.refresh_reqs();
        let reqs = swarm.reqs.as_deref().expect("the matrix is read");
        assert!(
            reqs.iter().all(|r| r.state == ReqState::DocsNotRead),
            "{load:?}: {:?}",
            reqs.iter().map(|r| r.state).collect::<Vec<_>>()
        );
        let counts = ReqCounts::of(reqs);
        assert_eq!((counts.traced, counts.docs_not_read), (0, 2));
        let text = docs_not_read_note(&swarm.docs).unwrap();
        assert!(text.starts_with(note.unwrap()), "{text}");
        assert!(
            text.to_lowercase().contains("doc status not read"),
            "{text}"
        );
        assert!(
            reqs[1].docs.iter().all(|d| d.status.is_none()) && !reqs[1].docs_read,
            "the detail says status not read, not \"not a Living Doc\""
        );
        let labels: Vec<_> = view::swarm_summary(0, Some(reqs))
            .into_iter()
            .map(|c| c.label.to_string())
            .collect();
        assert_eq!(labels, ["0 Leads", "0 / 2 REQ traced", "docs not read"]);
    }

    let mut swarm = SwarmState {
        matrix: MatrixState::Ready(rows),
        docs: Load::Ready(docs),
        ..SwarmState::default()
    };
    swarm.refresh_reqs();
    let states: Vec<_> = swarm.reqs.unwrap().iter().map(|r| r.state).collect();
    assert_eq!(
        states,
        [ReqState::Traced, ReqState::Gap],
        "once read, the drift shows"
    );
    assert_eq!(docs_not_read_note(&swarm.docs), None);

    let mut swarm = SwarmState::default();
    swarm.refresh_reqs();
    assert_eq!(swarm.reqs, None, "no matrix, no rows");
}

#[test]
fn the_header_summary_counts_leads_traced_reqs_and_gaps() {
    let reqs = req_rows(
        &[
            matrix_row(
                "REQ-1",
                vec![proof("T1", TicketState::Buildable)],
                &["c"],
                &["a"],
            ),
            matrix_row("REQ-2", Vec::new(), &[], &[]),
        ],
        None,
    );
    let labels = |chips: Vec<crate::components::SummaryChip>| {
        chips
            .into_iter()
            .map(|c| c.label.to_string())
            .collect::<Vec<_>>()
    };
    assert_eq!(
        labels(view::swarm_summary(2, Some(&reqs))),
        ["2 Leads", "0 / 2 REQ traced", "1 gap", "docs not read"]
    );
    assert_eq!(labels(view::swarm_summary(1, None)), ["1 Lead"]);
}

#[gpui::test]
fn opening_details_swarm_requests_living_docs_from_the_owner_device(cx: &mut gpui::TestAppContext) {
    use gpui::AppContext;
    use std::sync::Arc;

    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    let _guard = runtime.enter();

    for owner in [Some("owner-device"), None, Some("")] {
        let (out, mut requests) = tokio::sync::mpsc::channel::<String>(16);
        let (_replies, inbound) = tokio::sync::mpsc::channel::<String>(16);
        let state = cx.new(|_| crate::state::AppState::new());
        state.update(cx, |state, _| {
            state.set_test_engine(crate::state::EngineHandle::from_test_client(
                mast_rpc::RpcClient::new(out, inbound),
            ));
        });

        let mut snapshot = fixture_snapshot("space-1");
        snapshot.execution_space = owner.map(|device_id| mast_proto::ExecutionSpace {
            space_id: "space-1".into(),
            device_id: device_id.into(),
            ..Default::default()
        });
        let details = cx.new(|cx| {
            let mut details = WorkItemDetails::new(
                state,
                gpui::WeakEntity::new_invalid(),
                "space-1".into(),
                LAUNCH.into(),
                cx,
            );
            details.set_data(Some(Arc::new(snapshot)), Arc::default());
            details
        });
        let mut living_docs_requests = || {
            let mut params = Vec::new();
            while let Ok(frame) = requests.try_recv() {
                let request: serde_json::Value = serde_json::from_str(&frame).unwrap();
                if request["method"] == mast_rpc::methods::GET_LIVING_DOCS {
                    params.push(request["params"].clone());
                }
            }
            params
        };

        cx.run_until_parked();
        assert!(
            living_docs_requests().is_empty(),
            "closed Swarm must do no reads"
        );
        details.update(cx, |details, cx| {
            details.reveal_section("swarm", cx);
            let open = details.section_open("swarm", false, cx);
            details.sync_swarm_reads(open, cx);
        });
        cx.run_until_parked();
        assert_eq!(
            living_docs_requests(),
            [serde_json::json!({
                "spaceId": "space-1",
                "projectId": LAUNCH,
                "targetDeviceId": owner.filter(|id| !id.is_empty()),
            })]
        );
    }
}

#[test]
fn docs_and_matrix_say_why_they_are_empty_and_never_read_as_all_clear() {
    assert_eq!(
        docs_empty_line(&Load::Idle),
        Some("Reading Living Docs\u{2026}")
    );
    assert_eq!(
        docs_empty_line(&Load::Loading),
        Some("Reading Living Docs\u{2026}")
    );
    assert_eq!(
        docs_empty_line(&Load::Failed),
        Some("Living Docs unavailable.")
    );
    assert_eq!(
        docs_empty_line(&Load::Ready(Vec::new())),
        Some("No Living Docs recorded.")
    );
    assert_eq!(
        docs_empty_line(&Load::Ready(vec![living("a", DocDriftStatus::Fresh, &[])])),
        None
    );
    assert_eq!(
        matrix_empty_line(&MatrixState::Idle),
        Some("Reading the pinned plan\u{2026}")
    );
    assert_eq!(
        matrix_empty_line(&MatrixState::Loading),
        Some("Reading the pinned plan\u{2026}")
    );
    assert_eq!(
        matrix_empty_line(&MatrixState::NoPinnedPlan),
        Some("No pinned plan.")
    );
    assert_eq!(
        matrix_empty_line(&MatrixState::NoRequirements),
        Some("The pinned plan has no requirements matrix.")
    );
    assert_eq!(
        matrix_empty_line(&MatrixState::Unavailable),
        Some("Pinned plan unavailable.")
    );
    assert_eq!(matrix_empty_line(&MatrixState::Ready(Vec::new())), None);
}

#[test]
fn a_section_nobody_opened_has_asked_for_nothing() {
    // Reads start only in `sync_swarm_reads`; until then every read is idle.
    let state = SwarmState::default();
    assert!(!state.started);
    assert_eq!(state.docs, Load::Idle);
    assert_eq!(state.headroom, Load::Idle);
    assert_eq!(state.matrix, MatrixState::Idle);
    assert_eq!(
        (state.filter, state.expanded, state.show_all),
        (MatrixFilter::All, None, false)
    );
}
