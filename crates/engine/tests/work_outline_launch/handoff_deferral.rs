//! A chat the hand-off watcher holds back (at the quiet point, for its usage,
//! or behind a busy queue drain) is not judged again while nothing it was
//! judged on changes, and is handed off exactly once after the reason clears.

use super::*;
use std::collections::HashMap;
use std::sync::Mutex;

/// Counts the hand-off watcher's test events for one chat.
#[derive(Clone)]
struct HookCounts(Arc<Mutex<HashMap<String, usize>>>);

impl HookCounts {
    fn watch(core: &EngineCore, chat: &str) -> Self {
        let counts = Arc::new(Mutex::new(HashMap::new()));
        let (seen, owner) = (counts.clone(), chat.to_owned());
        core.sessions.agent_tokens().manager_status().set_test_hook(Some(Arc::new(move |event, chat| {
            if chat == owner {
                *seen.lock().unwrap().entry(event.to_owned()).or_insert(0) += 1;
            }
            false
        })));
        Self(counts)
    }

    fn get(&self, event: &str) -> usize {
        self.0.lock().unwrap().get(event).copied().unwrap_or(0)
    }

    /// Wait until `event` has fired `more` times beyond what it shows now.
    async fn wait_for_more(&self, event: &str, more: usize, what: &str) {
        let start = self.get(event);
        wait_for(|| self.get(event) >= start + more, what).await;
    }
}

const DEFERRED: &str = "handoff_deferred";
const MEMO_HIT: &str = "handoff_deferral_memo_hit";
const DRAIN_BUSY: &str = "handoff_drain_busy";

fn successors(rig: &Rig, source: &str) -> usize {
    rig.core.workspace.read_chats().unwrap().iter().filter(|chat| chat.hand_off_from.as_deref() == Some(source)).count()
}

async fn settled_manager_chat(rig: &Rig, op: &str) -> String {
    mark_project(rig).await;
    let source = launch(rig, &manager_params(rig, op, "Start managing")).await.unwrap().chat_id;
    wait_for(|| manager_chat(rig).as_deref() == Some(source.as_str()), "Manager role").await;
    settle(rig, &source).await;
    // An older status, so the successor starts from the usual prompt.
    publish_manager_status(&rig.core, &rig.client, &source, &format!("{op}-old-status")).await;
    source
}

/// Wait for the Manager's single status request and the hand-off that follows
/// it, then check nothing was asked or started twice.
async fn handed_off_once(rig: &Rig, source: &str) {
    wait_for(|| status_nudges(&rig.mock) == 1, "the status request at the quiet point").await;
    wait_for(|| manager_chat(rig).is_some_and(|chat| chat != source), "the hand-off").await;
    wait_for(|| rig.mock.turns().iter().any(|turn| turn.prompt.contains("Continue this project")), "the successor's first turn").await;
    assert_eq!(successors(rig, source), 1, "one successor");
    assert_eq!(status_nudges(&rig.mock), 1, "one status request");
}

#[tokio::test(flavor = "multi_thread")]
async fn a_manager_held_by_a_running_command_is_not_judged_again_until_it_ends() {
    let rig = rig().await;
    let source = settled_manager_chat(&rig, "memo-command-manager").await;
    let counts = HookCounts::watch(&rig.core, &source);
    let command = mast_engine::agent_tools::track_running_command_for_test(&source, "memo-run");
    // 250k of 1M: the absolute limit is due, not critical.
    finish_turn_at(&rig, &source, "memo-command-turn", 250_000, None).await;
    wait_for(|| counts.get(DEFERRED) > 0, "the quiet point to hold the request").await;
    counts.wait_for_more(MEMO_HIT, 1, "the memo to hold the deferral").await;
    let judged = counts.get(DEFERRED);
    // Several one-second passes later the chat has not been judged again.
    counts.wait_for_more(MEMO_HIT, 3, "more passes that skip the chat").await;
    assert_eq!(counts.get(DEFERRED), judged, "unchanged inputs are not judged again");
    assert_eq!(status_nudges(&rig.mock), 0, "nothing is asked while a command runs");
    drop(command);
    handed_off_once(&rig, &source).await;
    rig.core.shutdown().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_coordinator_held_by_a_running_command_hands_off_once_it_ends() {
    let rig = rig().await;
    let (source, worker) = coordinator_with_worker(&rig, "memo-coord").await;
    let counts = HookCounts::watch(&rig.core, &source);
    let command = mast_engine::agent_tools::track_running_command_for_test(&source, "memo-coord-run");
    finish_turn_at(&rig, &source, "memo-coord-turn", 250_000, None).await;
    wait_for(|| counts.get(DEFERRED) > 0, "the quiet point to hold the coordinator").await;
    counts.wait_for_more(MEMO_HIT, 1, "the memo to hold the deferral").await;
    let judged = counts.get(DEFERRED);
    counts.wait_for_more(MEMO_HIT, 3, "more passes that skip the coordinator").await;
    assert_eq!(counts.get(DEFERRED), judged, "unchanged inputs are not judged again");
    assert_eq!(coordinator_nudges(&rig.mock), 0);
    drop(command);
    wait_for(|| rig.core.workspace.chat(&source).unwrap().unwrap().archived, "the predecessor to be archived").await;
    assert_eq!(coordinator_nudges(&rig.mock), 1, "one status request");
    assert_eq!(successors(&rig, &source), 1, "one successor");
    assert_ne!(rig.core.workspace.chat(&worker).unwrap().unwrap().parent_chat_id.unwrap(), source);
    rig.core.shutdown().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_manager_waiting_for_its_usage_is_skipped_until_it_arrives_then_handed_off_once() {
    let rig = rig().await;
    let source = settled_manager_chat(&rig, "memo-unmeasured-manager").await;
    let counts = HookCounts::watch(&rig.core, &source);
    continue_chat(&rig, &source, "memo-unmeasured-turn", "No usage yet [hold]").await.unwrap();
    wait_for_prompt(&rig, "No usage yet", "turn start").await;
    rig.mock.release();
    let notices = |rig: &Rig| rig.core.doc_host.open(&source).unwrap().doc().read_entries().unwrap().iter()
        .filter(|entry| entry.parts.iter().any(|part| matches!(part, mast_doc::MessagePart::Text { text, .. } if text.contains("did not report its context window"))))
        .count();
    wait_for(|| notices(&rig) == 1, "the turn judged without usage").await;
    counts.wait_for_more(MEMO_HIT, 3, "passes that skip the unmeasured chat").await;
    assert_eq!(notices(&rig), 1, "the notice is written once");
    assert_eq!(manager_chat(&rig).as_deref(), Some(source.as_str()));
    rig.core.doc_host.open(&source).unwrap().doc().update_context_usage(Some(92), Some(100)).unwrap();
    wait_for(|| manager_chat(&rig).is_some_and(|chat| chat != source), "the hand-off after the late usage").await;
    assert_eq!(successors(&rig, &source), 1, "one successor");
    rig.core.shutdown().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_busy_queue_drain_is_judged_again_every_pass_and_hands_off_once_it_frees() {
    let rig = rig().await;
    let source = settled_manager_chat(&rig, "memo-drain-manager").await;
    let counts = HookCounts::watch(&rig.core, &source);
    let handle = rig.core.doc_host.open(&source).unwrap();
    rig.mock.hold_matching(Some("memo-drain-turn"));
    continue_chat(&rig, &source, "memo-drain-turn", "memo-drain-turn").await.unwrap();
    wait_for_prompt(&rig, "memo-drain-turn", "the turn to start").await;
    handle.doc().update_context_usage(Some(250_000), Some(1_000_000)).unwrap();
    let guard = handle.test_queue_drain_guard().await;
    rig.mock.hold_matching(None);
    rig.mock.release();
    // The busy lock is not remembered: every pass judges the chat again.
    counts.wait_for_more(DRAIN_BUSY, 3, "passes that find the drain busy").await;
    assert_eq!(counts.get(MEMO_HIT), 0, "a busy drain is never memoized");
    assert_eq!(status_nudges(&rig.mock), 0);
    drop(guard);
    handed_off_once(&rig, &source).await;
    rig.core.shutdown().await;
}
