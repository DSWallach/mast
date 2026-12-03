use super::*;
use mast_proto::directives::{CopyRetirement, DirectiveCopyKind};

fn copy(kind: DirectiveCopyKind, locator: &str) -> DirectiveCopy {
    DirectiveCopy {
        id: "copy-1".into(),
        directive_id: "dir-7".into(),
        kind,
        locator: locator.into(),
        device_id: Some("dev-a".into()),
        hash: None,
        retired_at: None,
        retirement: None,
        state: Default::default(),
        recorded_by: None,
        recorded_at: 1,
    }
}

fn target(id: &str, state: TerminalState) -> RetireTarget {
    RetireTarget {
        terminal_id: Some(id.into()),
        terminal_state: Some(state),
        labels: vec!["D-3".into()],
        text: "Desktop slots a–f.".into(),
    }
}

fn retirement(outcome: RetirementOutcome, id: &str, state: TerminalState, op: &str) -> CopyRetirement {
    CopyRetirement {
        at: 5,
        by_device_id: "dev-a".into(),
        outcome,
        reason: None,
        terminal_id: Some(id.into()),
        terminal_state: Some(state),
        op_id: op.into(),
    }
}

#[test]
fn work_is_needed_only_when_the_recorded_state_differs() {
    let fresh = copy(DirectiveCopyKind::ClaudeMemory, "/x");
    let now = target("dir-3", TerminalState::InForce);
    assert!(!needs_work(&fresh, None));
    assert!(needs_work(&fresh, Some(&now)));

    let mut done = fresh.clone();
    done.retirement = Some(retirement(RetirementOutcome::Retired, "dir-3", TerminalState::InForce, "op1"));
    assert!(!needs_work(&done, Some(&now)));
    assert!(needs_work(&done, None), "restore");
    assert!(needs_work(&done, Some(&target("dir-3", TerminalState::Expired))), "terminal state changed");
    assert!(needs_work(&done, Some(&target("dir-9", TerminalState::InForce))), "terminal changed");

    let mut dismissed = fresh.clone();
    dismissed.retirement = Some(retirement(RetirementOutcome::Dismissed, "dir-3", TerminalState::InForce, "op2"));
    assert!(!needs_work(&dismissed, Some(&now)), "a dismissal stays");
    assert!(needs_work(&dismissed, None), "until the directive applies again");

    let mut refused = fresh;
    refused.retirement = Some(retirement(RetirementOutcome::Refused, "dir-3", TerminalState::InForce, "op3"));
    assert!(needs_work(&refused, Some(&now)), "a diagnostic is retried");
}

#[test]
fn an_over_cap_copy_is_left_alone_while_retired_and_cleared_when_reversed() {
    let now = target("dir-3", TerminalState::InForce);
    let mut over = copy(DirectiveCopyKind::ChatPacket, "packet-40");
    over.retirement = Some(retirement(RetirementOutcome::OverCap, "", TerminalState::Unknown, "op1"));
    assert!(!needs_work(&over, Some(&now)), "not written again every pass");
    assert!(needs_work(&over, None), "reversed: the mark goes");
}

#[test]
fn a_restore_tombstone_is_not_a_recorded_state() {
    let now = target("dir-3", TerminalState::InForce);
    let mut restored = copy(DirectiveCopyKind::ClaudeMemory, "/x");
    restored.retirement = Some(retirement(RetirementOutcome::Unknown, "", TerminalState::Unknown, "clear-op"));
    assert!(!needs_work(&restored, None), "nothing is left to restore");
    assert!(needs_work(&restored, Some(&now)), "a new retirement is work");
    // The next retire is chained from the tombstone's op id, not from nothing.
    let after = retire_mutation(&restored, RetirementOutcome::Retired, None, Some(&now), false);
    let first = retire_mutation(&copy(DirectiveCopyKind::ClaudeMemory, "/x"), RetirementOutcome::Retired, None, Some(&now), false);
    assert_ne!(params(&after).operation_id, params(&first).operation_id);
}

#[test]
fn an_artifact_is_read_only_from_this_space_and_device_within_the_cap() {
    let small = Some(1024);
    assert!(artifact_readable("sp-1", "dev-a", "sp-1", "dev-a", small));
    assert!(!artifact_readable("sp-2", "dev-a", "sp-1", "dev-a", small), "another Space's artifact");
    assert!(!artifact_readable("sp-1", "dev-b", "sp-1", "dev-a", small), "an artifact on another device");
    assert!(!artifact_readable("sp-1", "dev-a", "sp-1", "dev-a", Some(memory::MAX_FILE_BYTES + 1)), "over the cap");
    assert!(artifact_readable("sp-1", "dev-a", "sp-1", "dev-a", Some(memory::MAX_FILE_BYTES)));
    assert!(!artifact_readable("sp-1", "dev-a", "sp-1", "dev-a", None), "no stored file");

    use mast_proto::ArtifactContentEncoding::{Base64, Utf8};
    assert_eq!(artifact_text(Utf8, 12, "plan text".into()).as_deref(), Some("plan text"));
    assert_eq!(artifact_text(Base64, 12, "aGk=".into()), None, "an image is not text");
    assert_eq!(artifact_text(Utf8, memory::MAX_FILE_BYTES + 1, "x".into()), None);
    // A text that no longer holds the wording is what clears the delta.
    assert!(!holds_stale_wording(&artifact_text(Utf8, 3, "Desktop slots a to f.".into()).unwrap(), "One job per slot a/b/c."));
}

#[test]
fn an_owed_copy_is_read_every_pass() {
    let now = target("dir-3", TerminalState::InForce);
    let mut waiting = copy(DirectiveCopyKind::Instruction, "instruction:i-1");
    waiting.retirement = Some(retirement(RetirementOutcome::Owed, "dir-3", TerminalState::InForce, "op1"));
    assert!(needs_work(&waiting, Some(&now)), "the proposal may have been reviewed");
    let mut doc = copy(DirectiveCopyKind::RepoDoc, "repo:docs/a.md");
    doc.retirement = waiting.retirement.clone();
    assert!(needs_work(&doc, Some(&now)), "the document may have been updated");
    let mut done = waiting;
    done.retirement = Some(retirement(RetirementOutcome::Retired, "dir-3", TerminalState::InForce, "op2"));
    assert!(!needs_work(&done, Some(&now)));
}

fn params(mutation: &WorkOutlineMutation) -> &RetireDirectiveCopyParams {
    match mutation {
        WorkOutlineMutation::RetireDirectiveCopy(p) => p,
        other => panic!("not a retire op: {}", other.op_name()),
    }
}

#[test]
fn the_operation_id_replays_a_retry_and_changes_across_a_restore_cycle() {
    let now = target("dir-3", TerminalState::InForce);
    let first = copy(DirectiveCopyKind::ClaudeMemory, "/x");
    let a = retire_mutation(&first, RetirementOutcome::Retired, None, Some(&now), false);
    let a_again = retire_mutation(&first, RetirementOutcome::Retired, None, Some(&now), false);
    assert_eq!(params(&a).operation_id, params(&a_again).operation_id, "a retry replays");

    let mut retired = first.clone();
    retired.retirement = Some(retirement(RetirementOutcome::Retired, "dir-3", TerminalState::InForce, &params(&a).operation_id));
    let restore = retire_mutation(&retired, RetirementOutcome::Unknown, None, None, true);
    assert_ne!(params(&restore).operation_id, params(&a).operation_id);
    assert!(params(&restore).clear);

    // After the restore the row is clear again; retiring again is a new write.
    let again = retire_mutation(&first, RetirementOutcome::Retired, None, Some(&now), false);
    let mut restored = first;
    // What the registry writes for a restore: a tombstone carrying the clear op id.
    restored.retirement = Some(retirement(
        RetirementOutcome::Unknown,
        "dir-3",
        TerminalState::InForce,
        &params(&restore).operation_id,
    ));
    let third = retire_mutation(&restored, RetirementOutcome::Retired, None, Some(&now), false);
    assert_ne!(params(&third).operation_id, params(&again).operation_id, "the previous op id is part of the key");
}

#[test]
fn doc_ids_follow_the_matrix_and_refuse_escapes() {
    let device = "dev-a";
    let id = |kind, locator: &str| doc_id_for(&copy(kind, locator), device);
    assert_eq!(id(DirectiveCopyKind::Artifact, "abc123").as_deref(), Some("artifact:abc123"));
    assert_eq!(id(DirectiveCopyKind::Artifact, "artifact:abc123").as_deref(), Some("artifact:abc123"));
    assert_eq!(id(DirectiveCopyKind::RepoDoc, "docs/mcp.md").as_deref(), Some("repo:docs/mcp.md"));
    assert_eq!(id(DirectiveCopyKind::RepoDoc, "repo:docs/mcp.md").as_deref(), Some("repo:docs/mcp.md"));
    assert_eq!(
        id(DirectiveCopyKind::RepoDoc, "/Users/david/Work/stash/plan.md").as_deref(),
        Some("file:dev-a:/Users/david/Work/stash/plan.md")
    );
    assert_eq!(id(DirectiveCopyKind::RepoDoc, "../outside.md"), None);
    assert_eq!(id(DirectiveCopyKind::RepoDoc, "repo:../outside.md"), None);
    assert_eq!(id(DirectiveCopyKind::RepoDoc, "repo:/etc/passwd"), None);
    assert_eq!(id(DirectiveCopyKind::RepoDoc, ""), None);
    assert_eq!(id(DirectiveCopyKind::ClaudeMemory, "/x"), None);
}

#[test]
fn file_doc_ids_split_once_after_the_device() {
    let windows = living_docs::file_doc_id("dev-a", r"C:\Users\david\stash\plan.md");
    assert_eq!(windows, r"file:dev-a:C:\Users\david\stash\plan.md");
    assert_eq!(living_docs::parse_file_doc_id(&windows), Some(("dev-a", r"C:\Users\david\stash\plan.md")));
    let colons = living_docs::file_doc_id("dev-a", "/tmp/a:b:c.md");
    assert_eq!(living_docs::parse_file_doc_id(&colons), Some(("dev-a", "/tmp/a:b:c.md")));
    assert_eq!(living_docs::parse_file_doc_id("repo:docs/x.md"), None);
    assert_eq!(living_docs::parse_file_doc_id("file:dev-a:"), None);
    // No prefix matcher takes it for a repo or artifact document.
    for doc in [&windows, &colons] {
        assert!(!doc.starts_with(living_docs::REPO_PREFIX) && !doc.starts_with(living_docs::ARTIFACT_PREFIX));
    }
}

fn space(path: &str, device: &str) -> Space {
    Space {
        id: "s1".into(),
        device_id: device.into(),
        path: path.into(),
        name: None,
        git_detected: false,
        git_checked_at: None,
        checkout_id: None,
        created_at: chrono::Utc::now(),
    }
}

#[test]
fn repo_documents_are_read_inside_the_folder_only() {
    let dir = tempfile::tempdir().unwrap();
    std::fs::create_dir_all(dir.path().join("docs")).unwrap();
    std::fs::write(dir.path().join("docs/mcp.md"), "slots a–f\n").unwrap();
    let outside = tempfile::tempdir().unwrap();
    std::fs::write(outside.path().join("secret.md"), "secret\n").unwrap();
    #[cfg(unix)]
    std::os::unix::fs::symlink(outside.path().join("secret.md"), dir.path().join("docs/link.md")).unwrap();
    let space = space(&dir.path().to_string_lossy(), "dev-a");
    assert_eq!(read_repo_doc(&space, "repo:docs/mcp.md", "dev-a").as_deref(), Some("slots a–f\n"));
    assert_eq!(read_repo_doc(&space, "repo:docs/mcp.md", "dev-b"), None, "another device's folder");
    assert_eq!(read_repo_doc(&space, "repo:../secret.md", "dev-a"), None);
    assert_eq!(read_repo_doc(&space, "repo:/etc/passwd", "dev-a"), None);
    #[cfg(unix)]
    assert_eq!(read_repo_doc(&space, "repo:docs/link.md", "dev-a"), None, "a symlink out");
    assert_eq!(read_repo_doc(&space, "artifact:abc", "dev-a"), None, "artifacts are not read here");
    assert_eq!(read_repo_doc(&space, "file:dev-a:/etc/passwd", "dev-a"), None, "file: rows are never read");
}

#[test]
fn stale_wording_is_found_whatever_the_whitespace() {
    assert!(holds_stale_wording("a\n  One job   per slot\n b", "One job per slot"));
    assert!(!holds_stale_wording("Desktop slots a–f", "One job per slot"));
    assert!(!holds_stale_wording("anything", ""));
}

#[test]
fn stale_wording_line_is_where_the_wording_starts() {
    assert_eq!(stale_wording_line("# T\n\nUse at most two\n  heavy jobs.\n", "at most two heavy jobs"), Some(3));
    assert_eq!(stale_wording_line("a\n(One job   per\nslot)", "One job per slot"), Some(2));
    assert_eq!(stale_wording_line("Desktop slots a–f", "One job per slot"), None);
    assert_eq!(stale_wording_line("anything", " "), None);
}

#[test]
fn the_banner_names_the_terminal_and_its_state() {
    let live = wanted_for(&target("dir-3", TerminalState::InForce), 1_790_000_000_000);
    assert!(live.banner.starts_with("SUPERSEDED 20"));
    assert_eq!(live.phrase, "SUPERSEDED by D-3");
    let expired = wanted_for(&target("dir-3", TerminalState::Expired), 1_790_000_000_000);
    assert_eq!(expired.phrase, "SUPERSEDED by D-3 (expired)");
    let lapsed = wanted_for(
        &RetireTarget { terminal_id: None, terminal_state: None, labels: vec![], text: "work item done".into() },
        1_790_000_000_000,
    );
    assert_eq!(lapsed.phrase, "EXPIRED");
    assert!(lapsed.banner.ends_with(": work item done"));
}

#[test]
fn extra_roots_come_from_the_setting_file_only_as_absolute_paths() {
    let dir = tempfile::tempdir().unwrap();
    assert!(read_extra_roots(dir.path()).is_empty());
    std::fs::write(dir.path().join(MEMORY_ROOTS_FILE), r#"["/abs/memory", "relative", 3]"#).unwrap();
    assert!(read_extra_roots(dir.path()).is_empty(), "a malformed list is ignored whole");
    std::fs::write(dir.path().join(MEMORY_ROOTS_FILE), r#"["/abs/memory", "relative"]"#).unwrap();
    assert_eq!(read_extra_roots(dir.path()), vec![PathBuf::from("/abs/memory")]);
}
