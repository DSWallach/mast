use std::collections::HashMap;
use std::sync::atomic::{AtomicUsize, Ordering};

use mast_proto::directives::ConflictSide;
use serde_json::json;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpListener;

use super::*;

const PLACEMENT_BODY: &str = r#"{"answers":{"placement":{"type":"choice","probabilities":{"directive_focus":0.7,"space_instruction":0.2,"drop":0.1}}}}"#;
const REPLACES_BODY: &str = r#"{"answers":{"replaces":{"type":"noul","noul":0.82}}}"#;
const DECISION_BODY: &str = r#"{"answers":{"standing_decision":{"type":"noul","noul":0.91}}}"#;
const NO_DECISION_BODY: &str = r#"{"answers":{"standing_decision":{"type":"noul","noul":0.12}}}"#;

/// A local System One stand-in that answers every request with `body` and
/// counts them.
async fn serve(body: &'static str) -> (String, Arc<AtomicUsize>) {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}/v1/systemone", listener.local_addr().unwrap());
    let count = Arc::new(AtomicUsize::new(0));
    let served = count.clone();
    tokio::spawn(async move {
        while let Ok((mut stream, _)) = listener.accept().await {
            served.fetch_add(1, Ordering::SeqCst);
            tokio::spawn(async move {
                let mut buf = vec![0u8; 65536];
                let _ = stream.read(&mut buf).await;
                let reply = format!(
                    "HTTP/1.1 200 OK\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{body}",
                    body.len()
                );
                let _ = stream.write_all(reply.as_bytes()).await;
            });
        }
    });
    (url, count)
}

fn service(dir: &tempfile::TempDir, key: Option<&str>, url: &str) -> Arc<DecisionSuggestions> {
    let service = Arc::new(DecisionSuggestions::new(dir.path().join("decision-suggestions")));
    service.configure(key.map(str::to_owned), url);
    service
}

fn set(service: &DecisionSuggestions, feature: Feature, mode: Mode) {
    let mut settings = service.status().settings;
    match feature {
        Feature::ImportClassification => settings.import_classification = Some(mode),
        Feature::Supersession => settings.supersession = Some(mode),
        Feature::UnrecordedDecision => settings.unrecorded_decision = Some(mode),
    }
    service.set_settings(settings).unwrap();
}

fn clause() -> ClauseInput {
    ClauseInput {
        subject: clause_subject("~/.claude/CLAUDE.md", "abc"),
        text: "Focus on the release this week.".into(),
        file_kind: "userInstructions".into(),
        target: "mastGlobal".into(),
    }
}

fn view(id: &str, status: serde_json::Value) -> DirectiveView {
    serde_json::from_value(json!({ "id": id, "label": id, "text": format!("text of {id}"), "status": status })).unwrap()
}

fn pair(left: &str, right: &str) -> ConflictPair {
    ConflictPair {
        left: ConflictSide { directive_id: Some(left.into()), label: left.into(), text: format!("text of {left}"), locator: None },
        right: ConflictSide { directive_id: Some(right.into()), label: right.into(), text: format!("text of {right}"), locator: None },
        may_replace_percent: None,
    }
}

fn suggestions(service: &DecisionSuggestions) -> Vec<LogRecord> {
    service.read_log().into_iter().filter(|r| matches!(r, LogRecord::Suggestion { .. })).collect()
}

fn outcomes(service: &DecisionSuggestions) -> Vec<String> {
    service
        .read_log()
        .into_iter()
        .filter_map(|r| match r {
            LogRecord::Outcome { outcome, .. } => Some(outcome),
            LogRecord::Suggestion { .. } => None,
        })
        .collect()
}

const MESSAGE: &str = "From now on every release gets a changelog entry.";

#[tokio::test]
async fn without_a_key_every_feature_is_off_and_nothing_is_asked() {
    let dir = tempfile::tempdir().unwrap();
    let (url, count) = serve(PLACEMENT_BODY).await;
    let service = service(&dir, None, &url);
    // Even a feature set to `suggest` is off without a key.
    set(&service, Feature::Supersession, Mode::Suggest);
    for feature in Feature::ALL {
        assert_eq!(service.mode(feature), Mode::Disabled);
    }
    let status = service.status();
    assert!(!status.health.key_configured);
    assert!(status.health.line.contains("missing"), "{}", status.health.line);
    assert_eq!(status.effective.supersession, Some(Mode::Disabled));
    assert_eq!(status.settings.supersession, Some(Mode::Suggest));

    assert!(service.classify_clauses(&[clause()], 1).await.is_empty());
    assert_eq!(service.import_proposed(&clause().subject, "mastGlobal", 1), None);
    let mut pairs = vec![pair("D-2", "D-1")];
    service.annotate_pairs("space", &mut pairs, &[view("D-2", json!({"state": "proposed"}))], 1);
    assert_eq!(pairs[0].may_replace_percent, None);
    service.check_message("space", "chat", "m1", MESSAGE, None, false);
    assert!(service.unrecorded("space", |_| true).is_empty());
    tokio::task::yield_now().await;
    assert_eq!(count.load(Ordering::SeqCst), 0);
    assert!(service.read_log().is_empty());
}

#[test]
fn the_test_process_never_reads_the_environment_key() {
    // The nextest setup sets the isolation marker; with it set, an
    // unconfigured service has no key whatever TYPESAFE_API_KEY says.
    if std::env::var_os("MAST_TEST_ORIGINAL_HOME").is_none() {
        return;
    }
    let dir = tempfile::tempdir().unwrap();
    let service = DecisionSuggestions::new(dir.path().to_path_buf());
    assert_eq!(service.key(), None);
    assert_eq!(service.mode(Feature::ImportClassification), Mode::Disabled);
}

#[tokio::test]
async fn with_a_key_the_default_is_shadow_logged_but_never_shown() {
    let dir = tempfile::tempdir().unwrap();
    let (url, count) = serve(PLACEMENT_BODY).await;
    let service = service(&dir, Some("k"), &url);
    for feature in Feature::ALL {
        assert_eq!(service.mode(feature), Mode::Shadow);
    }
    assert!(service.status().health.key_configured);

    let hints = service.classify_clauses(&[clause()], 10).await;
    assert!(hints.is_empty(), "shadow shows nothing");
    assert_eq!(count.load(Ordering::SeqCst), 1);
    let logged = suggestions(&service);
    assert!(
        matches!(&logged[..], [LogRecord::Suggestion { mode: Mode::Shadow, answer, percent: 70, .. }] if answer == "directive:focus"),
        "{logged:?}"
    );
    // The proposal records no placement, but the outcome is logged.
    assert_eq!(service.import_proposed(&clause().subject, "mastGlobal", 11), None);
    assert_eq!(outcomes(&service), ["mastGlobal"]);
    // Asked once: a second import does not ask again.
    service.classify_clauses(&[clause()], 12).await;
    assert_eq!(count.load(Ordering::SeqCst), 1);
}

#[tokio::test]
async fn import_classification_in_suggest_mode_feeds_the_hint_and_the_proposal() {
    let dir = tempfile::tempdir().unwrap();
    let (url, _) = serve(PLACEMENT_BODY).await;
    let service = service(&dir, Some("k"), &url);
    set(&service, Feature::ImportClassification, Mode::Suggest);
    let hints = service.classify_clauses(&[clause()], 10).await;
    assert_eq!(hints.get(&clause().subject), Some(&Placement::Directive(DirectiveKind::Focus)));
    let placement = service.import_proposed(&clause().subject, "mastGlobal", 11);
    assert_eq!(placement.map(Placement::as_str), Some("directive:focus"));
}

#[tokio::test]
async fn supersession_is_scored_once_and_shown_only_in_suggest_mode() {
    let dir = tempfile::tempdir().unwrap();
    let (url, count) = serve(REPLACES_BODY).await;
    let service = service(&dir, Some("k"), &url);
    let views = [view("D-2", json!({"state": "proposed"})), view("D-1", json!({"state": "active"}))];
    let todo = vec![("D-2>D-1".to_owned(), pair_key("text of D-2", "text of D-1"), "text of D-2".to_owned(), "text of D-1".to_owned())];
    service.score_pairs("space", Mode::Shadow, todo).await;
    assert_eq!(count.load(Ordering::SeqCst), 1);

    // Shadow: scored, cached, not shown, nothing asked again.
    let mut pairs = vec![pair("D-2", "D-1")];
    service.annotate_pairs("space", &mut pairs, &views, 20);
    assert_eq!(pairs[0].may_replace_percent, None);
    tokio::task::yield_now().await;
    assert_eq!(count.load(Ordering::SeqCst), 1);

    set(&service, Feature::Supersession, Mode::Suggest);
    service.annotate_pairs("space", &mut pairs, &views, 21);
    assert_eq!(pairs[0].may_replace_percent, Some(82));
    // A pair whose left row is not a proposal is never annotated.
    let mut reversed = vec![pair("D-1", "D-2")];
    service.annotate_pairs("space", &mut reversed, &views, 22);
    assert_eq!(reversed[0].may_replace_percent, None);
}

#[tokio::test]
async fn supersession_outcomes_follow_the_left_row() {
    let dir = tempfile::tempdir().unwrap();
    let (url, _) = serve(REPLACES_BODY).await;
    let service = service(&dir, Some("k"), &url);
    for (left, right) in [("D-2", "D-1"), ("D-4", "D-3"), ("D-6", "D-5")] {
        let todo = vec![(format!("{left}>{right}"), pair_key(left, right), left.to_owned(), right.to_owned())];
        service.score_pairs("space", Mode::Shadow, todo).await;
    }
    assert_eq!(pending_subjects(&service).len(), 3);
    let mut replaced = view("D-2", json!({"state": "active"}));
    replaced.supersedes = vec!["D-1".into()];
    let views = [
        replaced,
        view("D-4", json!({"state": "active"})),
        view("D-6", json!({"state": "rejected"})),
    ];
    service.observe("space", &views, 30);
    let mut got = outcomes(&service);
    got.sort();
    assert_eq!(got, ["kept", "rejected", "replaced"]);
    assert!(pending_subjects(&service).is_empty());
    // Another Space's rows settle nothing of this one's.
    let dir = tempfile::tempdir().unwrap();
    let other = self::service(&dir, Some("k"), &url);
    other.score_pairs("space", Mode::Shadow, vec![("D-2>D-1".into(), "k1".into(), "a".into(), "b".into())]).await;
    other.observe("elsewhere", &views, 30);
    assert!(outcomes(&other).is_empty());
}

#[tokio::test]
async fn unrecorded_decisions_flag_record_and_dismiss_in_suggest_mode() {
    let dir = tempfile::tempdir().unwrap();
    let (url, _) = serve(DECISION_BODY).await;
    let service = service(&dir, Some("k"), &url);
    set(&service, Feature::UnrecordedDecision, Mode::Suggest);
    service.score_message(Mode::Suggest, "space", "chat", "m1", MESSAGE, Some("proj".into()), 100).await;
    service.score_message(Mode::Suggest, "space", "chat", "m2", MESSAGE, None, 200).await;
    let rows = service.unrecorded("space", |_| true);
    assert_eq!(rows.len(), 2);
    assert_eq!((rows[0].message_id.as_str(), rows[0].percent), ("m2", 91));
    assert_eq!(rows[1].scope_item_id.as_deref(), Some("proj"));
    assert_eq!(rows[1].quote, MESSAGE);
    assert!(rows[0].id.starts_with("unrecorded:"));
    assert!(service.unrecorded("other-space", |_| true).is_empty());
    assert_eq!(service.unrecorded("space", |scope| scope.is_none()).len(), 1);

    // Recording a directive that cites m1 settles it.
    let mut recorded = view("D-9", json!({"state": "proposed"}));
    recorded.source = DirectiveSource::UserMessage {
        chat_id: "chat".into(),
        message_id: "m1".into(),
        excerpt: String::new(),
        content_hash: String::new(),
    };
    service.observe("space", &[recorded], 300);
    let rows = service.unrecorded("space", |_| true);
    assert_eq!(rows.iter().map(|r| r.message_id.as_str()).collect::<Vec<_>>(), ["m2"]);
    assert_eq!(outcomes(&service), ["recorded"]);

    assert!(service.dismiss(&rows[0].id, 400));
    assert!(!service.dismiss(&rows[0].id, 401));
    assert!(service.unrecorded("space", |_| true).is_empty());
    assert_eq!(outcomes(&service), ["recorded", "dismissed"]);
}

#[tokio::test]
async fn unrecorded_decisions_in_shadow_are_logged_and_never_shown() {
    let dir = tempfile::tempdir().unwrap();
    let (url, _) = serve(DECISION_BODY).await;
    let service = service(&dir, Some("k"), &url);
    service.score_message(Mode::Shadow, "space", "chat", "m1", MESSAGE, None, 100).await;
    assert!(matches!(&suggestions(&service)[..], [LogRecord::Suggestion { mode: Mode::Shadow, answer, .. }] if answer == "decision"));
    assert!(service.unrecorded("space", |_| true).is_empty());
    // Even switched to suggest later, a shadow answer is not shown.
    set(&service, Feature::UnrecordedDecision, Mode::Suggest);
    assert!(service.unrecorded("space", |_| true).is_empty());
    // Unanswered for seven days, it lapses.
    service.observe("space", &[], 100 + LAPSE_MS);
    assert_eq!(outcomes(&service), ["lapsed"]);
}

#[tokio::test]
async fn a_message_stating_nothing_waits_for_no_outcome() {
    let dir = tempfile::tempdir().unwrap();
    let (url, _) = serve(NO_DECISION_BODY).await;
    let service = service(&dir, Some("k"), &url);
    service.score_message(Mode::Suggest, "space", "chat", "m1", MESSAGE, None, 100).await;
    assert!(matches!(&suggestions(&service)[..], [LogRecord::Suggestion { answer, percent: 12, .. }] if answer == "none"));
    assert!(pending_subjects(&service).is_empty());
    assert!(service.state().asked.contains(&(Feature::UnrecordedDecision, "chat/m1".to_owned())));
}

#[tokio::test]
async fn check_message_skips_short_and_already_proposed_messages() {
    let dir = tempfile::tempdir().unwrap();
    let (url, count) = serve(DECISION_BODY).await;
    let service = service(&dir, Some("k"), &url);
    service.check_message("space", "chat", "m1", "ok go", None, false);
    service.check_message("space", "chat", "m2", MESSAGE, None, true);
    assert!(service.state().in_flight.is_empty());
    tokio::task::yield_now().await;
    assert_eq!(count.load(Ordering::SeqCst), 0);
}

#[tokio::test]
async fn the_log_rebuilds_the_state_on_reload() {
    let dir = tempfile::tempdir().unwrap();
    let (url, count) = serve(REPLACES_BODY).await;
    {
        let service = service(&dir, Some("k"), &url);
        set(&service, Feature::Supersession, Mode::Suggest);
        let todo = vec![("D-2>D-1".to_owned(), pair_key("text of D-2", "text of D-1"), "text of D-2".into(), "text of D-1".into())];
        service.score_pairs("space", Mode::Suggest, todo).await;
    }
    let service = service(&dir, Some("k"), &url);
    assert_eq!(service.mode(Feature::Supersession), Mode::Suggest);
    assert_eq!(pending_subjects(&service).into_iter().collect::<Vec<_>>(), ["D-2>D-1"]);
    let mut pairs = vec![pair("D-2", "D-1")];
    service.annotate_pairs("space", &mut pairs, &[view("D-2", json!({"state": "proposed"}))], 5);
    assert_eq!(pairs[0].may_replace_percent, Some(82));
    tokio::task::yield_now().await;
    assert_eq!(count.load(Ordering::SeqCst), 1, "answered from the log, not asked again");
}

#[test]
fn settings_reject_unknown_modes() {
    let dir = tempfile::tempdir().unwrap();
    let service = DecisionSuggestions::new(dir.path().to_path_buf());
    let settings = DecisionSuggestionSettings { supersession: Some(Mode::Unknown), ..Default::default() };
    assert!(service.set_settings(settings).is_err());
    assert!(!dir.path().join("settings.json").exists());
}

#[test]
fn effective_modes() {
    assert_eq!(effective(None, false), Mode::Disabled);
    assert_eq!(effective(Some(Mode::Suggest), false), Mode::Disabled);
    assert_eq!(effective(None, true), Mode::Shadow);
    assert_eq!(effective(Some(Mode::Suggest), true), Mode::Suggest);
    assert_eq!(effective(Some(Mode::Disabled), true), Mode::Disabled);
    assert_eq!(effective(Some(Mode::Unknown), true), Mode::Disabled);
}

#[test]
fn placement_answers_take_the_argmax_above_the_floor() {
    let body: serde_json::Value = serde_json::from_str(PLACEMENT_BODY).unwrap();
    assert_eq!(parse_placement(&body).map(|(p, _)| p), Some(Placement::Directive(DirectiveKind::Focus)));
    let flat = json!({"answers": {"placement": {"probabilities": {"skill": 0.3, "hook": 0.35, "drop": 0.35}}}});
    assert_eq!(parse_placement(&flat), None);
    assert_eq!(parse_placement(&json!({"answers": {}})), None);
    for (_, placement) in PLACEMENTS {
        assert_eq!(Placement::parse(placement.as_str()), Some(*placement));
    }
    assert_eq!(parse_noul(&json!({"answers": {"q": {"noul": 1.7}}}), "q"), Some(1.0));
    assert_eq!(parse_noul(&json!({"answers": {"q": {"noul": "x"}}}), "q"), None);
}

#[test]
fn scope_matches_ancestors_either_way() {
    let parents: HashMap<&str, Option<&str>> =
        [("root", None), ("proj", Some("root")), ("lead", Some("proj")), ("other", Some("root"))].into_iter().collect();
    assert!(in_scope(Some("proj"), Some("proj"), &parents));
    assert!(in_scope(Some("proj"), Some("root"), &parents), "a Manager above the project");
    assert!(in_scope(Some("proj"), Some("lead"), &parents), "a Lead under it");
    assert!(!in_scope(Some("proj"), Some("other"), &parents));
    assert!(in_scope(None, Some("other"), &parents));
    assert!(in_scope(Some("proj"), None, &parents));
}
