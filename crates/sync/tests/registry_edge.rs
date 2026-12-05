//! Live-edge interop: two Rust `RegistryClient`s converge through a REAL
//! RegistryRoom Durable Object (the TS implementation in
//! edge/src/registry-room.ts), proving the JSON protocol and the mirrored
//! merge semantics are byte-compatible across the language boundary.
//!
//! Ignored by default — requires the TS edge running (`wrangler dev` in
//! `edge/` with AUTH_MODE=dev). Run with:
//!
//! ```sh
//! MAST_EDGE_WS=ws://127.0.0.1:27640 cargo test -p mast-sync --test registry_edge -- --ignored
//! ```

use std::sync::{Arc, Mutex};
use std::time::Duration;

use chrono::{DateTime, Utc};
use mast_doc::RegistryDoc;
use mast_proto::{Chat, Session, SessionStatus};
use mast_sync::RegistryClient;

fn ts(ms: i64) -> DateTime<Utc> {
    DateTime::from_timestamp_millis(ms).unwrap_or(DateTime::UNIX_EPOCH)
}

fn chat(id: &str, device_id: &str) -> Chat {
    Chat {
        id: id.into(),
        device_id: device_id.into(),
        title: Some("live chat".into()),
        archived: false,
        cwd: Some("/tmp".into()),
        branch: None,
        checkout_id: None,
        source_context: None,
        config: None,
        last_message_preview: None,
        last_message_at: None,
        created_at: ts(2_000),
        harness_session_id: None,
        harness_session_cwd: None,
        actual_model: None,
        scheduled_task: None,
        scheduled_task_info: None,
        standing_role_successor: None,
        launch_role: None,
        hand_off_from: None,
        handed_off_to: None,
        parent_chat_id: None,
        side_of: None,
        followup_of: None,
        side_absorbed_through: None,
        space_id: None,
        last_seen_at: None,
        room_gen: None,
        linked_pr_url: None,
        linked_pr_source: None,
        linked_ticket_id: None,
        linked_ticket_source: None,
    }
}

async fn wait_until(mut condition: impl FnMut() -> bool) {
    tokio::time::timeout(Duration::from_secs(30), async {
        loop {
            if condition() {
                return;
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
    })
    .await
    .expect("condition not reached in time");
}

fn edge_url(org: &str, user: &str) -> String {
    let base = mast_proto::env::var("MAST_EDGE_WS")
        .expect("set MAST_EDGE_WS to the edge origin, e.g. ws://127.0.0.1:27640");
    // Dev-mode bearer `user@org` carries the org claim the registry route checks.
    format!("{base}/registry/{org}/ws?token={user}@{org}&device=it")
}

#[tokio::test]
#[ignore = "requires a live edge: set MAST_EDGE_WS (e.g. ws://127.0.0.1:27640)"]
async fn two_rust_clients_converge_through_a_real_registry_do() {
    let org = format!("org{}", uuid::Uuid::new_v4().simple());
    let url = edge_url(&org, "alice");

    let doc_a = Arc::new(Mutex::new(RegistryDoc::new("dev-live-a")));
    let doc_b = Arc::new(Mutex::new(RegistryDoc::new("dev-live-b")));

    // A pushes rows through the real DO.
    {
        let mut doc = doc_a.lock().unwrap();
        doc.upsert_chat(&chat("chat-live", "dev-live-a")).unwrap();
        doc.upsert_session(&Session {
            last_completed_turn: None,
            awaiting_input: None,
            last_turn_tool_failures: None, todo_progress: None, job_wait: None,
            chat_id: "chat-live".into(),
            device_id: "dev-live-a".into(),
            status: SessionStatus::Working,
            started_at: Some(ts(3_000)),
            updated_at: ts(3_500),
        })
        .unwrap();
    }
    let client_a = RegistryClient::connect(&url, doc_a.clone(), "dev-live-a")
        .await
        .expect("a connects to the real DO");
    client_a.nudge();
    wait_until(|| doc_a.lock().unwrap().pending_len() == 0).await;

    // B joins fresh and receives the full state from the DO's row table.
    let client_b = RegistryClient::connect(&url, doc_b.clone(), "dev-live-b")
        .await
        .expect("b connects to the real DO");
    wait_until(|| {
        let doc = doc_b.lock().unwrap();
        doc.read_chats().unwrap().len() == 1 && doc.read_sessions().unwrap().len() == 1
    })
    .await;

    // Live broadcast: B renames, A observes through the DO fan-out.
    {
        let mut doc = doc_b.lock().unwrap();
        assert!(doc.rename_chat("chat-live", "renamed via DO").unwrap());
    }
    client_b.nudge();
    wait_until(|| {
        doc_a
            .lock()
            .unwrap()
            .chat("chat-live")
            .unwrap()
            .is_some_and(|c| c.title.as_deref() == Some("renamed via DO"))
    })
    .await;

    // Concurrent same-field writes settle identically on both sides (the TS
    // merge and the Rust merge agree on the winner).
    {
        doc_a
            .lock()
            .unwrap()
            .rename_chat("chat-live", "A wins?")
            .unwrap();
        doc_b
            .lock()
            .unwrap()
            .rename_chat("chat-live", "B wins?")
            .unwrap();
    }
    client_a.nudge();
    client_b.nudge();
    wait_until(|| {
        doc_a.lock().unwrap().pending_len() == 0 && doc_b.lock().unwrap().pending_len() == 0
    })
    .await;
    wait_until(|| {
        let a = doc_a
            .lock()
            .unwrap()
            .chat("chat-live")
            .unwrap()
            .unwrap()
            .title;
        let b = doc_b
            .lock()
            .unwrap()
            .chat("chat-live")
            .unwrap()
            .unwrap()
            .title;
        a == b
    })
    .await;

    // Presence beats cross the DO.
    client_a.set_presence(987_654);
    wait_until(|| client_b.presence().get("dev-live-a") == Some(&987_654)).await;

    // Probe round-trips against the real room.
    client_a.probe();
    tokio::time::sleep(Duration::from_millis(300)).await;
    let stats = client_a.stats();
    assert!(stats.connected);
    assert_eq!(stats.disconnects, 0);

    client_a.shutdown().await;
    client_b.shutdown().await;
}

#[tokio::test]
#[ignore = "requires a live edge: set MAST_EDGE_WS (e.g. ws://127.0.0.1:27640)"]
async fn cursor_delta_and_churn_stay_bounded_on_a_real_do() {
    let org = format!("org{}", uuid::Uuid::new_v4().simple());
    let url = edge_url(&org, "alice");

    let doc = Arc::new(Mutex::new(RegistryDoc::new("dev-churn")));
    {
        let mut d = doc.lock().unwrap();
        d.upsert_chat(&chat("chat-churn", "dev-churn")).unwrap();
    }
    let client = RegistryClient::connect(&url, doc.clone(), "dev-churn")
        .await
        .expect("connects");
    client.nudge();
    wait_until(|| doc.lock().unwrap().pending_len() == 0).await;

    // 500 status flips against the real DO: state must stay 2 rows.
    for i in 0..500i64 {
        {
            let mut d = doc.lock().unwrap();
            d.upsert_session(&Session {
                last_completed_turn: None,
                awaiting_input: None,
                last_turn_tool_failures: None, todo_progress: None, job_wait: None,
                chat_id: "chat-churn".into(),
                device_id: "dev-churn".into(),
                status: if i % 2 == 0 {
                    SessionStatus::Working
                } else {
                    SessionStatus::Idle
                },
                started_at: Some(ts(i)),
                updated_at: ts(i + 1),
            })
            .unwrap();
        }
        if i % 50 == 0 {
            client.nudge();
            wait_until(|| doc.lock().unwrap().pending_len() == 0).await;
        }
    }
    client.nudge();
    wait_until(|| doc.lock().unwrap().pending_len() == 0).await;
    let cursor = doc.lock().unwrap().cursor();
    client.shutdown().await;

    // A fresh device full-syncs 2 rows — not 501 updates of history.
    let doc_b = Arc::new(Mutex::new(RegistryDoc::new("dev-churn-b")));
    let client_b = RegistryClient::connect(&url, doc_b.clone(), "dev-churn-b")
        .await
        .expect("b connects");
    wait_until(|| {
        let d = doc_b.lock().unwrap();
        d.read_chats().unwrap().len() == 1 && d.read_sessions().unwrap().len() == 1
    })
    .await;
    assert!(doc_b.lock().unwrap().cursor() >= cursor);
    client_b.shutdown().await;
}

#[tokio::test]
#[ignore = "requires a live edge: set MAST_EDGE_WS (e.g. ws://127.0.0.1:27640)"]
async fn a_standing_role_rotation_converges_through_a_real_registry_do() {
    use mast_proto::work_outline::{
        CreateWorkItemParams, WorkOutlineActor, WorkOutlineActorKind, WorkOutlineMutation,
        WorkOutlinePlacement,
    };
    use mast_proto::{Space, StandingRoleKind};
    let org = format!("org{}", uuid::Uuid::new_v4().simple());
    let url = edge_url(&org, "alice");
    let doc_a = Arc::new(Mutex::new(RegistryDoc::new("dev-role-a")));
    let doc_b = Arc::new(Mutex::new(RegistryDoc::new("dev-role-b")));
    let item = {
        let mut doc = doc_a.lock().unwrap();
        doc.upsert_space(&Space {
            id: "space".into(),
            device_id: "dev-role-a".into(),
            path: "/tmp/role".into(),
            name: None,
            git_detected: false,
            git_checked_at: None,
            checkout_id: None,
            created_at: ts(1_500),
        })
        .unwrap();
        let actor = WorkOutlineActor {
            kind: WorkOutlineActorKind::User,
            device_id: "dev-role-a".into(),
            chat_id: None,
            message_id: None,
        };
        let item = doc
            .apply_work_outline_mutation(
                &WorkOutlineMutation::CreateWorkItem(CreateWorkItemParams {
                    space_id: "space".into(),
                    parent_work_item_id: None,
                    placement: WorkOutlinePlacement::Last,
                    title: "Manager".into(),
                    description: None,
                    status: None,
                    operation_id: "live-role-item".into(),
                }),
                &actor,
                1_700_000_000_000,
            )
            .unwrap()
            .work_item_id
            .unwrap();
        for id in ["first", "second"] {
            let mut row = chat(id, "dev-role-a");
            row.space_id = Some("space".into());
            doc.upsert_chat(&row).unwrap();
        }
        doc.adopt_standing_role(StandingRoleKind::Manager, &item, "first", &[]).unwrap();
        item
    };
    let client_a = RegistryClient::connect(&url, doc_a.clone(), "dev-role-a").await.expect("a connects");
    client_a.nudge();
    wait_until(|| doc_a.lock().unwrap().pending_len() == 0).await;
    let client_b = RegistryClient::connect(&url, doc_b.clone(), "dev-role-b").await.expect("b connects");
    wait_until(|| {
        doc_b.lock().unwrap().standing_role_chat(StandingRoleKind::Manager, &item).as_deref() == Some("first")
    })
    .await;

    doc_a
        .lock()
        .unwrap()
        .rotate_standing_role(StandingRoleKind::Manager, &item, "first", "second")
        .unwrap();
    client_a.nudge();
    wait_until(|| {
        let doc = doc_b.lock().unwrap();
        if doc.standing_role_chat(StandingRoleKind::Manager, &item).as_deref() != Some("second") {
            return false;
        }
        let first = doc.chat("first").unwrap().unwrap();
        assert!(
            first.archived && first.standing_role_successor.as_deref() == Some("second"),
            "the role moved before its predecessor was hidden"
        );
        true
    })
    .await;
    client_a.shutdown().await;
    client_b.shutdown().await;
}

#[path = "../../../test_support/isolation.rs"]
mod test_isolation;

/// Daily Briefing edge acceptance against the real TS edge: the four
/// briefing row kinds (new to the edge), a chunked edition with its `#i`
/// part rows included, are accepted (the push is acknowledged; a rejected
/// batch would wedge sync) and converge on a fresh device. Run this against
/// the deployed edge build before advertising `briefing-v1`.
#[tokio::test]
#[ignore = "requires a live edge: set MAST_EDGE_WS (e.g. ws://127.0.0.1:27640)"]
async fn briefing_rows_converge_through_a_real_registry_do() {
    use mast_proto::briefing::{KIND_BRIEFING_BINDING, KIND_BRIEFING_EDITION, KIND_BRIEFING_FEED, KIND_BRIEFING_SETTINGS};
    use serde_json::{Value, json};
    use std::collections::BTreeMap;

    let org = format!("org{}", uuid::Uuid::new_v4().simple());
    let url = edge_url(&org, "alice");
    let doc_a = Arc::new(Mutex::new(RegistryDoc::new("dev-live-a")));
    let doc_b = Arc::new(Mutex::new(RegistryDoc::new("dev-live-b")));
    let ix = |pairs: &[(&str, &str)]| -> BTreeMap<String, Value> {
        pairs.iter().map(|(k, v)| ((*k).to_owned(), Value::from(*v))).collect()
    };
    let big = "line \"quoted\" \\ 🙂\n".repeat(4_000);
    let rows: Vec<(&str, &str, BTreeMap<String, Value>, Value)> = vec![
        (KIND_BRIEFING_SETTINGS, "space:sp", ix(&[]), json!({"enabled": true})),
        (KIND_BRIEFING_BINDING, "dev-live-a/t1", ix(&[("device", "dev-live-a"), ("briefing", "space:sp")]), json!({"t": 1})),
        (KIND_BRIEFING_FEED, "dev-live-a/t1/2026-12-03/space:sp", ix(&[("device", "dev-live-a"), ("date", "2026-12-03")]), json!({"body": big.clone()})),
        (KIND_BRIEFING_EDITION, "space:sp/2026-12-03", ix(&[("briefing", "space:sp"), ("date", "2026-12-03")]), json!({"body": big})),
    ];
    {
        let mut doc = doc_a.lock().unwrap();
        for (kind, id, index, value) in &rows {
            doc.put_briefing_row(kind, id, index.clone(), value).unwrap();
        }
    }
    let client_a = RegistryClient::connect(&url, doc_a.clone(), "dev-live-a").await.expect("a connects to the real DO");
    client_a.nudge();
    wait_until(|| doc_a.lock().unwrap().pending_len() == 0).await;
    let client_b = RegistryClient::connect(&url, doc_b.clone(), "dev-live-b").await.expect("b connects to the real DO");
    wait_until(|| {
        let doc = doc_b.lock().unwrap();
        rows.iter().all(|(kind, id, _, value)| doc.briefing_row::<Value>(kind, id).ok().flatten().as_ref() == Some(value))
    })
    .await;
    client_a.shutdown().await;
    client_b.shutdown().await;
}
