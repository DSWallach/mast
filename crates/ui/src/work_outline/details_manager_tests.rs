use super::*;
use crate::work_outline::model::tests::chat;
use crate::work_outline::store::{fixture_ids, fixture_snapshot};
use mast_proto::StandingRoleModel;

const SPACE: &str = "s1";

fn role(holder: Option<&str>, chain: &[&str]) -> StandingRole {
    StandingRole {
        id: "r".into(),
        role: StandingRoleKind::Manager,
        scope_item_id: fixture_ids::API.into(),
        current_chat_id: holder.map(str::to_owned),
        chain: chain.iter().map(|c| (*c).to_owned()).collect(),
        fallback_chain: Vec::new(),
        state: StandingRoleState::Idle,
        worker_model: None,
        read_only: None,
    }
}

fn snapshot_with(role: Option<StandingRole>) -> WorkOutlineSnapshot {
    let mut snapshot = fixture_snapshot(SPACE);
    snapshot.standing_roles.extend(role);
    snapshot
}

#[test]
fn a_vacant_slot_reads_vacant_with_defaults_and_no_history() {
    let view = manager_view(&snapshot_with(None), fixture_ids::API, &[]);
    assert_eq!((view.holder, view.state), (None, "Vacant"));
    assert!(view.read_only, "a project that never chose runs read-only");
    assert_eq!(view.worker_model, "claude-code, claude-sonnet-5-5");
    assert!(view.fallback.is_empty() && view.history.is_empty());
}

#[test]
fn an_occupied_slot_names_the_holder_its_state_settings_and_history() {
    let mut role = role(Some("c2"), &["c1", "c2"]);
    role.state = StandingRoleState::HandingOff;
    role.read_only = Some(false);
    role.worker_model = Some(StandingRoleModel { harness: "codex".into(), model: None });
    role.fallback_chain = vec![StandingRoleModel { harness: "codex".into(), model: None }];
    let chats = [chat("c1", Some(SPACE)), chat("c2", Some(SPACE))];
    let view = manager_view(&snapshot_with(Some(role)), fixture_ids::API, &chats);
    assert_eq!(view.holder.as_deref(), Some("c2"));
    assert_eq!(view.holder_title.as_deref(), Some("Chat c2"));
    assert_eq!(view.state, "Hand-off in progress");
    assert!(!view.read_only);
    assert_eq!(view.worker_model, "codex");
    assert_eq!(view.fallback, ["1. codex"]);
    assert_eq!(view.history, ["2. Chat c2 (current)", "1. Chat c1"]);
}

#[test]
fn only_ordinary_live_chats_of_the_space_are_offered_newest_first() {
    let mut worker = chat("worker", Some(SPACE));
    worker.parent_chat_id = Some("c9".into());
    let mut archived = chat("archived", Some(SPACE));
    archived.archived = true;
    let mut newer = chat("newer", Some(SPACE));
    newer.activity = 9;
    let chats = [
        chat("older", Some(SPACE)),
        newer,
        worker,
        archived,
        chat("elsewhere", Some("other")),
        chat("former-manager", Some(SPACE)),
        chat("side", Some(SPACE)),
    ];
    let snapshot = snapshot_with(Some(role(None, &["former-manager"])));
    let ids: Vec<_> = adoptable_chats(&snapshot, &chats, SPACE, |id| id != "side").into_iter().map(|(id, _)| id).collect();
    assert_eq!(ids, ["newer", "older"]);
}

#[test]
fn the_picker_is_capped() {
    let chats: Vec<_> = (0..20).map(|n| chat(&format!("c{n:02}"), Some(SPACE))).collect();
    assert_eq!(adoptable_chats(&snapshot_with(None), &chats, SPACE, |_| true).len(), MAX_CANDIDATES);
}

#[test]
fn hand_off_keeps_the_holders_model_and_archives_it() {
    let params = hand_off_params("c2", "Release 4", "op-1".into());
    assert_eq!((params.chat_id.as_str(), params.operation_id.as_str(), params.archive), ("c2", "op-1", Some(true)));
    assert!(params.harness.is_none() && params.model.is_none() && params.reasoning.is_none());
    assert!(params.summary.contains("Release 4") && params.summary.contains("manager-status"));
}
