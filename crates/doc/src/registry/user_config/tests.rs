//! User-config row tests. Every test name contains `user_config` so the
//! REQ-1 acceptance filter (`-E 'test(user_config)'`) runs them all.

use std::collections::HashMap;

use mast_proto::user_config::{
    CreateUserHookParams, CreateUserInstructionParams, DeviceScope, HarnessScope,
    PutUserSkillParams, ReorderParams, SkillFileInput, UpdateUserHookParams,
    UpdateUserInstructionParams, UserConfigSource, limits,
};
use mast_proto::work_outline::{WorkOutlineActor, WorkOutlineActorKind, WorkOutlineErrorCode};

use super::super::tests::{server_round, space};
use super::*;

fn actor(kind: WorkOutlineActorKind, device: &str) -> WorkOutlineActor {
    WorkOutlineActor {
        kind,
        device_id: device.to_owned(),
        chat_id: (kind == WorkOutlineActorKind::Agent).then(|| "chat-1".to_owned()),
        message_id: None,
    }
}

fn user(device: &str) -> WorkOutlineActor {
    actor(WorkOutlineActorKind::User, device)
}

fn instruction(op: &str, text: &str) -> CreateUserInstructionParams {
    CreateUserInstructionParams {
        operation_id: op.to_owned(),
        text: text.to_owned(),
        before_id: None,
        source: None,
    }
}

fn skill(op: &str, files: Vec<SkillFileInput>) -> PutUserSkillParams {
    PutUserSkillParams {
        id: None,
        operation_id: op.to_owned(),
        name: "release-notes".to_owned(),
        description: "Write release notes".to_owned(),
        enabled: true,
        harnesses: HarnessScope::All,
        files,
        source: None,
    }
}

fn file(path: &str, content: String) -> SkillFileInput {
    SkillFileInput { path: path.to_owned(), content, executable: false }
}

fn hook(op: &str) -> CreateUserHookParams {
    CreateUserHookParams {
        operation_id: op.to_owned(),
        event: "postToolUse".to_owned(),
        matcher: Some("Bash".to_owned()),
        command: "scripts/trim-output.sh".to_owned(),
        timeout_secs: Some(30),
        enabled: true,
        harnesses: HarnessScope::All,
        devices: None,
        source: None,
    }
}

#[test]
fn user_config_rows_sync_to_a_paired_device() {
    let mut a = RegistryDoc::new("dev-a");
    let mut b = RegistryDoc::new("dev-b");
    let first = a
        .create_user_instruction(&instruction("op-1", "Prefer small commits."), &user("dev-a"), 1_000)
        .unwrap();
    let second = a
        .create_user_instruction(&instruction("op-2", "Never push to fedora."), &user("dev-a"), 1_001)
        .unwrap();
    let big = "x".repeat(100 * 1024) + "\"quoted\"\n";
    let skill_id = a
        .put_user_skill(
            &skill(
                "op-3",
                vec![
                    file("SKILL.md", "# Release notes\n".to_owned()),
                    SkillFileInput { path: "scripts/run.sh".into(), content: big.clone(), executable: true },
                ],
            ),
            &user("dev-a"),
            1_002,
        )
        .unwrap();
    let hook_id = a.create_user_hook(&hook("op-4"), &user("dev-a"), 1_003).unwrap();

    let mut server = HashMap::new();
    let mut seq = 0u64;
    server_round(&mut server, &mut seq, &mut [&mut a, &mut b]);

    assert_eq!(a.user_instructions(false), b.user_instructions(false));
    let ids: Vec<_> = b.user_instructions(false).into_iter().map(|i| i.id).collect();
    assert_eq!(ids, vec![first.clone(), second.clone()]);
    let got = &b.user_instructions(false)[0];
    assert_eq!(got.text, "Prefer small commits.");
    assert_eq!(got.meta.created_by.device_id, "dev-a");
    assert_eq!(got.meta.created_by.kind, WorkOutlineActorKind::User);
    assert_eq!(got.meta.source, UserConfigSource::User);

    let skills = b.user_skills();
    assert_eq!(skills, a.user_skills());
    assert_eq!(skills.len(), 1);
    assert_eq!(skills[0].id, skill_id);
    let run = skills[0].files.iter().find(|f| f.path == "scripts/run.sh").unwrap();
    assert_eq!(run.content.as_deref(), Some(big.as_str()));
    assert!(run.executable);
    assert_eq!(run.size, big.len());

    let hooks = b.user_hooks();
    assert_eq!(hooks.len(), 1);
    assert_eq!(hooks[0].id, hook_id);
    // The hook runs only on the device that created it until widened.
    assert_eq!(hooks[0].devices, DeviceScope::Only(vec!["dev-a".into()]));
    assert_eq!(b.user_hooks_for("dev-b", "claude").len(), 0);
    assert_eq!(a.user_hooks_for("dev-a", "claude").len(), 1);

    // An edit on B (reorder + widen) reaches A.
    b.update_user_instruction(
        &UpdateUserInstructionParams {
            id: second.clone(),
            reorder: Some(ReorderParams { after_id: None, before_id: Some(first.clone()) }),
            ..Default::default()
        },
        &user("dev-b"),
        2_000,
    )
    .unwrap();
    b.update_user_hook(
        &UpdateUserHookParams { id: hook_id, devices: Some(DeviceScope::All), ..Default::default() },
        &user("dev-b"),
        2_001,
    )
    .unwrap();
    server_round(&mut server, &mut seq, &mut [&mut a, &mut b]);
    let ids: Vec<_> = a.user_instructions(false).into_iter().map(|i| i.id).collect();
    assert_eq!(ids, vec![second, first]);
    assert_eq!(a.user_hooks_for("dev-b", "codex").len(), 1);
    assert_eq!(a.pending_len(), 0);
    assert_eq!(b.pending_len(), 0);
}

#[test]
fn user_config_instruction_refuses_non_user_actor_first() {
    let mut doc = RegistryDoc::new("dev-a");
    // Over-long text AND a non-user actor: the actor rule answers first.
    let long = "y".repeat(limits::MAX_INSTRUCTION_CHARS + 1);
    for kind in [WorkOutlineActorKind::Agent, WorkOutlineActorKind::System] {
        let e = doc
            .create_user_instruction(&instruction("op-x", &long), &actor(kind, "dev-a"), 1)
            .unwrap_err();
        assert_eq!(e.code, WorkOutlineErrorCode::Unauthorized, "{kind:?}: {e:?}");
    }
    assert_eq!(doc.pending_len(), 0);
    // The user gets the size refusal instead.
    let e = doc
        .create_user_instruction(&instruction("op-x", &long), &user("dev-a"), 1)
        .unwrap_err();
    assert_eq!(e.code, WorkOutlineErrorCode::LimitExceeded);

    let id = doc
        .create_user_instruction(&instruction("op-y", "ok"), &user("dev-a"), 1)
        .unwrap();
    let agent = actor(WorkOutlineActorKind::Agent, "dev-a");
    let edit = UpdateUserInstructionParams { id, archived: Some(true), ..Default::default() };
    assert_eq!(
        doc.update_user_instruction(&edit, &agent, 2).unwrap_err().code,
        WorkOutlineErrorCode::Unauthorized
    );
    // Agents cannot write skills or hooks either.
    assert_eq!(
        doc.put_user_skill(&skill("op-s", vec![]), &agent, 3).unwrap_err().code,
        WorkOutlineErrorCode::Unauthorized
    );
    assert_eq!(
        doc.create_user_hook(&hook("op-h"), &agent, 3).unwrap_err().code,
        WorkOutlineErrorCode::Unauthorized
    );
    doc.update_user_instruction(&edit, &user("dev-a"), 2).unwrap();
    assert!(doc.user_instructions(false).is_empty());
    assert_eq!(doc.user_instructions(true).len(), 1);
}

#[test]
fn user_config_skill_over_the_cap_is_refused_with_its_size() {
    let mut doc = RegistryDoc::new("dev-a");
    // 1.1 MiB in 128 KiB files (each file is within its own cap).
    let total = 1_153_434usize;
    let per = limits::MAX_SKILL_FILE_BYTES;
    let mut files = Vec::new();
    let mut left = total;
    let mut n = 0;
    while left > 0 {
        let size = left.min(per);
        files.push(file(&format!("ref/{n}.md"), "z".repeat(size)));
        left -= size;
        n += 1;
    }
    let e = doc.put_user_skill(&skill("op-big", files), &user("dev-a"), 1).unwrap_err();
    assert_eq!(e.code, WorkOutlineErrorCode::LimitExceeded);
    assert!(e.message.contains("1.1 MiB (1153434 bytes)"), "{}", e.message);
    assert_eq!(doc.pending_len(), 0);

    // One file over 128 KiB is refused with that file's size.
    let e = doc
        .put_user_skill(&skill("op-file", vec![file("big.md", "z".repeat(per + 1))]), &user("dev-a"), 1)
        .unwrap_err();
    assert!(e.message.contains("big.md is 128.0 KiB (131073 bytes)"), "{}", e.message);

    // Exactly 1 MiB fits, chunked under the op cap.
    let files: Vec<_> = (0..8).map(|i| file(&format!("ref/{i}.md"), "\"".repeat(per))).collect();
    let id = doc.put_user_skill(&skill("op-max", files), &user("dev-a"), 1).unwrap();
    let skills = doc.user_skills();
    let s = skills.iter().find(|s| s.id == id).unwrap();
    assert_eq!(s.files.len(), 8);
    assert!(s.files.iter().all(|f| f.content.as_deref().map(str::len) == Some(per)));
}

#[test]
fn user_config_skill_rewrite_replaces_files_and_chunks() {
    let mut doc = RegistryDoc::new("dev-a");
    let long = "é".repeat(40_000);
    let id = doc
        .put_user_skill(
            &skill("op-1", vec![file("a.md", long.clone()), file("b.md", "b".into())]),
            &user("dev-a"),
            1,
        )
        .unwrap();
    let rows_before = doc.overlay_rows(KIND_USER_SKILL_FILES).len();
    assert!(rows_before > 2, "long file is chunked");

    let mut p = skill("op-2", vec![file("a.md", "short".into())]);
    p.id = Some(id.clone());
    p.source = Some(UserConfigSource::Import {
        locator: "~/.claude/skills/release-notes".into(),
        content_hash: "a".repeat(64),
    });
    doc.put_user_skill(&p, &actor(WorkOutlineActorKind::System, "dev-a"), 2).unwrap();
    let skills = doc.user_skills();
    assert_eq!(skills.len(), 1);
    assert_eq!(skills[0].files.len(), 1);
    assert_eq!(skills[0].files[0].content.as_deref(), Some("short"));
    assert!(matches!(skills[0].meta.source, UserConfigSource::Import { .. }));
    // Old chunks and the dropped file are gone.
    assert_eq!(doc.overlay_rows(KIND_USER_SKILL_FILES).len(), 1);

    // An incomplete file (a chunk not yet synced) reads as content None.
    let mut fresh = RegistryDoc::new("dev-c");
    let rows: Vec<RegistryRow> = doc
        .overlay_rows(KIND_USER_SKILL_FILES)
        .into_iter()
        .chain(doc.overlay_rows(KIND_USER_SKILLS))
        .collect();
    let _ = fresh.apply_rows(1, rows);
    assert_eq!(fresh.user_skills()[0].files[0].content.as_deref(), Some("short"));

    let mut p = skill("op-3", vec![file("a.md", long)]);
    p.id = Some(id);
    doc.put_user_skill(&p, &user("dev-a"), 3).unwrap();
    let rows: Vec<RegistryRow> = doc
        .overlay_rows(KIND_USER_SKILL_FILES)
        .into_iter()
        .filter(|r| !r.id.ends_with(".1"))
        .chain(doc.overlay_rows(KIND_USER_SKILLS))
        .collect();
    let mut partial = RegistryDoc::new("dev-d");
    let _ = partial.apply_rows(1, rows);
    assert_eq!(partial.user_skills()[0].files[0].content, None);
}

#[test]
fn user_config_chunks_fit_the_op_cap() {
    for content in [
        "a".repeat(300_000),
        "\u{1}".repeat(50_000),
        "😀".repeat(30_000),
        String::new(),
    ] {
        let chunks = split_chunks(&content);
        assert_eq!(chunks.concat(), content);
        for c in chunks {
            let units = serde_json::to_string(c).unwrap().encode_utf16().count();
            assert!(units <= limits::MAX_CHUNK_UTF16_UNITS + 2, "{units}");
        }
    }
}

/// A peer without `user-config-v1` (it only ever runs its own writes,
/// including bulk deletes and a server re-seed) never removes the rows.
#[test]
fn user_config_rows_survive_a_peer_without_the_capability() {
    let mut a = RegistryDoc::new("dev-a");
    let mut old = RegistryDoc::new("dev-old");
    a.create_user_instruction(&instruction("op-1", "Keep me."), &user("dev-a"), 1).unwrap();
    a.create_user_hook(&hook("op-2"), &user("dev-a"), 1).unwrap();
    let mut server = HashMap::new();
    let mut seq = 0u64;
    server_round(&mut server, &mut seq, &mut [&mut a, &mut old]);

    // The older peer's own writes: a Space and its deletion.
    old.upsert_space(&space("space-1", "dev-old", "/tmp/s")).unwrap();
    old.delete_space("space-1").unwrap();
    server_round(&mut server, &mut seq, &mut [&mut a, &mut old]);
    // The server loses state; the older peer re-seeds from what it holds.
    let _ = old.apply_state(0, true, 0, Vec::new());
    server.clear();
    seq = 0;
    server_round(&mut server, &mut seq, &mut [&mut old]);
    let mut b = RegistryDoc::new("dev-b");
    let rows: Vec<RegistryRow> = server.values().cloned().collect();
    let _ = b.apply_state(seq, true, 0, rows);
    assert_eq!(b.user_instructions(false).len(), 1);
    assert_eq!(b.user_instructions(false)[0].text, "Keep me.");
    assert_eq!(b.user_hooks().len(), 1);
}

#[test]
fn user_config_create_is_idempotent_and_never_revives() {
    let mut doc = RegistryDoc::new("dev-a");
    let p = instruction("op-1", "Same");
    let id = doc.create_user_instruction(&p, &user("dev-a"), 1).unwrap();
    let pending = doc.pending_len();
    assert_eq!(doc.create_user_instruction(&p, &user("dev-a"), 2).unwrap(), id);
    assert_eq!(doc.pending_len(), pending);
    assert_eq!(
        doc.create_user_instruction(&instruction("op-1", "Different"), &user("dev-a"), 2)
            .unwrap_err()
            .code,
        WorkOutlineErrorCode::OperationConflict
    );
    doc.delete_row_ops(&[(KIND_USER_INSTRUCTIONS, &id)]);
    assert_eq!(
        doc.create_user_instruction(&p, &user("dev-a"), 3).unwrap_err().code,
        WorkOutlineErrorCode::NotFound
    );
}

#[test]
fn user_config_skill_paths_are_checked() {
    let mut doc = RegistryDoc::new("dev-a");
    for bad in ["", "/etc/passwd", "../x", "a//b", "a\\b", "./a"] {
        let e = doc
            .put_user_skill(&skill("op", vec![file(bad, "x".into())]), &user("dev-a"), 1)
            .unwrap_err();
        assert_eq!(e.code, WorkOutlineErrorCode::Invalid, "{bad}");
    }
    let e = doc
        .put_user_skill(
            &skill("op", vec![file("a.md", "1".into()), file("a.md", "2".into())]),
            &user("dev-a"),
            1,
        )
        .unwrap_err();
    assert_eq!(e.code, WorkOutlineErrorCode::Invalid);
}
