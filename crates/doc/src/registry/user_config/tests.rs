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
    SkillFileInput {
        path: path.to_owned(),
        content,
        executable: false,
    }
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
        .create_user_instruction(
            &instruction("op-1", "Prefer small commits."),
            &user("dev-a"),
            1_000,
        )
        .unwrap();
    let second = a
        .create_user_instruction(
            &instruction("op-2", "Never push to fedora."),
            &user("dev-a"),
            1_001,
        )
        .unwrap();
    let big = "x".repeat(100 * 1024) + "\"quoted\"\n";
    let skill_id = a
        .put_user_skill(
            &skill(
                "op-3",
                vec![
                    file("SKILL.md", "# Release notes\n".to_owned()),
                    SkillFileInput {
                        path: "scripts/run.sh".into(),
                        content: big.clone(),
                        executable: true,
                    },
                ],
            ),
            &user("dev-a"),
            1_002,
        )
        .unwrap();
    let hook_id = a
        .create_user_hook(&hook("op-4"), &user("dev-a"), 1_003)
        .unwrap();

    let mut server = HashMap::new();
    let mut seq = 0u64;
    server_round(&mut server, &mut seq, &mut [&mut a, &mut b]);

    assert_eq!(a.user_instructions(false), b.user_instructions(false));
    let ids: Vec<_> = b
        .user_instructions(false)
        .into_iter()
        .map(|i| i.id)
        .collect();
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
    let run = skills[0]
        .files
        .iter()
        .find(|f| f.path == "scripts/run.sh")
        .unwrap();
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
            reorder: Some(ReorderParams {
                after_id: None,
                before_id: Some(first.clone()),
            }),
            ..Default::default()
        },
        &user("dev-b"),
        2_000,
    )
    .unwrap();
    b.update_user_hook(
        &UpdateUserHookParams {
            id: hook_id,
            devices: Some(DeviceScope::All),
            ..Default::default()
        },
        &user("dev-b"),
        2_001,
    )
    .unwrap();
    server_round(&mut server, &mut seq, &mut [&mut a, &mut b]);
    let ids: Vec<_> = a
        .user_instructions(false)
        .into_iter()
        .map(|i| i.id)
        .collect();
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
        assert_eq!(
            e.code,
            WorkOutlineErrorCode::Unauthorized,
            "{kind:?}: {e:?}"
        );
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
    let edit = UpdateUserInstructionParams {
        id,
        archived: Some(true),
        ..Default::default()
    };
    assert_eq!(
        doc.update_user_instruction(&edit, &agent, 2)
            .unwrap_err()
            .code,
        WorkOutlineErrorCode::Unauthorized
    );
    // Agents cannot write skills or hooks either.
    assert_eq!(
        doc.put_user_skill(&skill("op-s", vec![]), &agent, 3)
            .unwrap_err()
            .code,
        WorkOutlineErrorCode::Unauthorized
    );
    assert_eq!(
        doc.create_user_hook(&hook("op-h"), &agent, 3)
            .unwrap_err()
            .code,
        WorkOutlineErrorCode::Unauthorized
    );
    doc.update_user_instruction(&edit, &user("dev-a"), 2)
        .unwrap();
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
    let e = doc
        .put_user_skill(&skill("op-big", files), &user("dev-a"), 1)
        .unwrap_err();
    assert_eq!(e.code, WorkOutlineErrorCode::LimitExceeded);
    assert!(
        e.message.contains("1.1 MiB (1153434 bytes)"),
        "{}",
        e.message
    );
    assert_eq!(doc.pending_len(), 0);

    // One file over 128 KiB is refused with that file's size.
    let e = doc
        .put_user_skill(
            &skill("op-file", vec![file("big.md", "z".repeat(per + 1))]),
            &user("dev-a"),
            1,
        )
        .unwrap_err();
    assert!(
        e.message.contains("big.md is 128.0 KiB (131073 bytes)"),
        "{}",
        e.message
    );

    // Exactly 1 MiB fits, chunked under the op cap.
    let files: Vec<_> = (0..8)
        .map(|i| file(&format!("ref/{i}.md"), "\"".repeat(per)))
        .collect();
    let id = doc
        .put_user_skill(&skill("op-max", files), &user("dev-a"), 1)
        .unwrap();
    let skills = doc.user_skills();
    let s = skills.iter().find(|s| s.id == id).unwrap();
    assert_eq!(s.files.len(), 8);
    assert!(
        s.files
            .iter()
            .all(|f| f.content.as_deref().map(str::len) == Some(per))
    );
}

#[test]
fn user_config_skill_rewrite_replaces_files_and_chunks() {
    let mut doc = RegistryDoc::new("dev-a");
    let long = "é".repeat(40_000);
    let id = doc
        .put_user_skill(
            &skill(
                "op-1",
                vec![file("a.md", long.clone()), file("b.md", "b".into())],
            ),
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
    doc.put_user_skill(&p, &actor(WorkOutlineActorKind::System, "dev-a"), 2)
        .unwrap();
    let skills = doc.user_skills();
    assert_eq!(skills.len(), 1);
    assert_eq!(skills[0].files.len(), 1);
    assert_eq!(skills[0].files[0].content.as_deref(), Some("short"));
    assert!(matches!(
        skills[0].meta.source,
        UserConfigSource::Import { .. }
    ));
    // Old chunks, the dropped file and the old put record are gone: one
    // file row and the new put record remain.
    assert_eq!(file_rows(&doc).len(), 1);
    assert_eq!(doc.overlay_rows(KIND_USER_SKILL_FILES).len(), 2);

    // An incomplete file (a chunk not yet synced) reads as content None.
    let mut fresh = RegistryDoc::new("dev-c");
    let rows: Vec<RegistryRow> = doc
        .overlay_rows(KIND_USER_SKILL_FILES)
        .into_iter()
        .chain(doc.overlay_rows(KIND_USER_SKILLS))
        .collect();
    let _ = fresh.apply_rows(1, rows);
    assert_eq!(
        fresh.user_skills()[0].files[0].content.as_deref(),
        Some("short")
    );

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
    let s = &partial.user_skills()[0];
    assert_eq!(s.files[0].content, None);
    assert!(!s.complete);
    assert!(doc.user_skills()[0].complete);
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
    a.create_user_instruction(&instruction("op-1", "Keep me."), &user("dev-a"), 1)
        .unwrap();
    a.create_user_hook(&hook("op-2"), &user("dev-a"), 1)
        .unwrap();
    let mut server = HashMap::new();
    let mut seq = 0u64;
    server_round(&mut server, &mut seq, &mut [&mut a, &mut old]);

    // The older peer's own writes: a Space and its deletion.
    old.upsert_space(&space("space-1", "dev-old", "/tmp/s"))
        .unwrap();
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
    assert_eq!(
        doc.create_user_instruction(&p, &user("dev-a"), 2).unwrap(),
        id
    );
    assert_eq!(doc.pending_len(), pending);
    assert_eq!(
        doc.create_user_instruction(&instruction("op-1", "Different"), &user("dev-a"), 2)
            .unwrap_err()
            .code,
        WorkOutlineErrorCode::OperationConflict
    );
    doc.delete_row_ops(&[(KIND_USER_INSTRUCTIONS, &id)]);
    assert_eq!(
        doc.create_user_instruction(&p, &user("dev-a"), 3)
            .unwrap_err()
            .code,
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
            &skill(
                "op",
                vec![file("a.md", "1".into()), file("a.md", "2".into())],
            ),
            &user("dev-a"),
            1,
        )
        .unwrap_err();
    assert_eq!(e.code, WorkOutlineErrorCode::Invalid);
}

#[test]
fn user_config_skill_names_are_checked() {
    let mut doc = RegistryDoc::new("dev-a");
    for bad in [".hidden", "a/b", "..", "has space", "naïve", "a\\b"] {
        let mut sk = skill("op", vec![file("SKILL.md", "x".into())]);
        sk.name = bad.into();
        let e = doc.put_user_skill(&sk, &user("dev-a"), 1).unwrap_err();
        assert_eq!(e.code, WorkOutlineErrorCode::Invalid, "{bad}");
    }
    for good in ["release-notes", "v1.2_x", "A"] {
        let mut sk = skill(&format!("op-{good}"), vec![file("SKILL.md", "x".into())]);
        sk.name = good.into();
        doc.put_user_skill(&sk, &user("dev-a"), 1).unwrap();
    }
}

fn file_rows(doc: &RegistryDoc) -> Vec<RegistryRow> {
    doc.overlay_rows(KIND_USER_SKILL_FILES)
        .into_iter()
        .filter(|r| !r.fields.contains_key("chunkOf") && !r.fields.contains_key("putOf"))
        .collect()
}

/// Push only the first `n` of `from`'s pending batches through the
/// simulated server, deliver the merged rows to `from` and `others`, ack
/// them, and leave the rest queued (as after a dropped connection).
fn push_first(
    server: &mut HashMap<(String, String), RegistryRow>,
    seq: &mut u64,
    from: &mut RegistryDoc,
    n: usize,
    others: &mut [&mut RegistryDoc],
) {
    let batches = from.take_pushable();
    for batch in batches.into_iter().take(n) {
        *seq += 1;
        let mut touched: Vec<RegistryRow> = Vec::new();
        for op in &batch.ops {
            let key = (op.kind.clone(), op.id.clone());
            let (next, changed) = apply_op(server.get(&key), op);
            if let Some(mut next) = next
                && changed
            {
                next.seq = *seq;
                server.insert(key, next.clone());
                touched.retain(|r| !(r.kind == next.kind && r.id == next.id));
                touched.push(next);
            }
        }
        let _ = from.apply_rows(*seq, touched.clone());
        for doc in others.iter_mut() {
            let _ = doc.apply_rows(*seq, touched.clone());
        }
        from.ack_batch(&batch.batch, *seq);
    }
    from.mark_disconnected();
}

/// A clock far ahead of the wall clock, so `doc`'s next writes win LWW.
fn run_ahead(doc: &mut RegistryDoc) {
    let ms = chrono::Utc::now().timestamp_millis() + 600_000;
    doc.observe_clock(&format!("{ms:013}-000000-zz"));
}

fn op_cap() -> usize {
    mast_proto::work_outline::limits::MAX_OP_UTF16_UNITS
}

/// Every row the server holds re-seeds (server reset) within the op cap.
fn assert_server_reseeds_fit(server: &HashMap<(String, String), RegistryRow>) {
    for row in server.values() {
        let units = seed_units_with_reserve(row);
        assert!(
            units <= op_cap(),
            "{} {} re-seeds as {units} units",
            row.kind,
            row.id
        );
    }
}

fn big_files(prefix: &str, n: usize) -> Vec<SkillFileInput> {
    (0..n)
        .map(|i| {
            file(
                &format!("{prefix}/{i}.md"),
                prefix.repeat(limits::MAX_SKILL_FILE_BYTES / prefix.len()),
            )
        })
        .collect()
}

/// Review fix 1: two devices replace one skill's whole file set at once.
/// The merge is one complete revision, never a union over the caps.
#[test]
fn user_config_concurrent_skill_puts_keep_one_revision() {
    let mut a = RegistryDoc::new("dev-a");
    let mut b = RegistryDoc::new("dev-b");
    let id = a
        .put_user_skill(&skill("op-0", big_files("o", 2)), &user("dev-a"), 1)
        .unwrap();
    let mut server = HashMap::new();
    let mut seq = 0u64;
    server_round(&mut server, &mut seq, &mut [&mut a, &mut b]);

    // Each side writes a full 1 MiB set; the union would be 2 MiB.
    let mut pa = skill("op-a", big_files("a", 8));
    pa.id = Some(id.clone());
    let mut pb = skill("op-b", big_files("b", 8));
    pb.id = Some(id.clone());
    a.put_user_skill(&pa, &user("dev-a"), 10).unwrap();
    b.put_user_skill(&pb, &user("dev-b"), 10).unwrap();
    server_round(&mut server, &mut seq, &mut [&mut a, &mut b]);

    let sa = a.user_skills();
    assert_eq!(sa, b.user_skills());
    let s = &sa[0];
    assert!(s.complete, "the winning revision is whole");
    assert_eq!(s.files.len(), 8);
    let first = &s.files[0].path[..1];
    assert!(
        s.files.iter().all(|f| f.path.starts_with(first)),
        "no mixed revisions"
    );
    let total: usize = s.files.iter().map(|f| f.size).sum();
    assert!(total <= limits::MAX_SKILL_BYTES);
    assert_server_reseeds_fit(&server);

    // The next put clears the losing revision's rows.
    let mut pc = skill("op-c", vec![file("c.md", "c".into())]);
    pc.id = Some(id);
    a.put_user_skill(&pc, &user("dev-a"), 20).unwrap();
    server_round(&mut server, &mut seq, &mut [&mut a, &mut b]);
    assert_eq!(file_rows(&b).len(), 1);
    assert_eq!(b.overlay_rows(KIND_USER_SKILL_FILES).len(), 2);
    assert!(b.user_skills()[0].complete);
}

/// Review round 2, D: every field has a limit, so the per-field merge of
/// concurrent edits stays within the op cap in its re-seed encoding. Each
/// kind is written with every field at its worst-case escaped size and the
/// longest device ids, edited concurrently on two devices, merged, re-seeded
/// after a server reset and read back.
#[test]
fn user_config_merged_rows_reseed_within_the_op_cap() {
    let dev_a = format!("a{}", "d".repeat(limits::MAX_CLOCK_DEVICE_CHARS - 1));
    let dev_b = format!("b{}", "d".repeat(limits::MAX_CLOCK_DEVICE_CHARS - 1));
    let mut a = RegistryDoc::new(&dev_a);
    let mut b = RegistryDoc::new(&dev_b);
    let long_id = |c: char| c.to_string().repeat(limits::MAX_SCOPE_ID_CHARS);
    let who = |device: &str| WorkOutlineActor {
        kind: WorkOutlineActorKind::System,
        device_id: device.to_owned(),
        chat_id: Some(long_id('c')),
        message_id: Some(long_id('m')),
    };
    let ids = |c: char| -> Vec<String> {
        (0..limits::MAX_SCOPE_IDS)
            .map(|i| {
                format!(
                    "{i:02}{}",
                    c.to_string().repeat(limits::MAX_SCOPE_ID_CHARS - 2)
                )
            })
            .collect()
    };
    let import = UserConfigSource::Import {
        locator: "\"".repeat(limits::MAX_IMPORT_LOCATOR_CHARS),
        content_hash: "f".repeat(64),
    };
    let ctl = |n: usize| "\u{1}".repeat(n);

    // Hook: every field at its limit.
    let mut h = hook("op-h");
    h.event = "\"".repeat(limits::MAX_HOOK_EVENT_CHARS);
    h.matcher = Some("\"".repeat(limits::MAX_HOOK_MATCHER_CHARS));
    h.command = ctl(limits::MAX_HOOK_COMMAND_UTF16_UNITS / 6);
    h.timeout_secs = Some(limits::MAX_HOOK_TIMEOUT_SECS);
    h.harnesses = HarnessScope::Only(ids('h'));
    h.devices = Some(DeviceScope::Only(ids('d')));
    h.source = Some(import.clone());
    let hook_id = a.create_user_hook(&h, &who(&dev_a), 1).unwrap();
    // One more control character is over the escaped-size limit.
    let mut over = h.clone();
    over.operation_id = "op-h2".into();
    over.command = ctl(limits::MAX_HOOK_COMMAND_UTF16_UNITS / 6 + 1);
    assert_eq!(
        a.create_user_hook(&over, &who(&dev_a), 1).unwrap_err().code,
        WorkOutlineErrorCode::LimitExceeded
    );
    // Over-long or odd scope ids are refused.
    let mut odd = h.clone();
    odd.operation_id = "op-h3".into();
    odd.devices = Some(DeviceScope::Only(vec![
        "x".repeat(limits::MAX_SCOPE_ID_CHARS + 1),
    ]));
    assert_eq!(
        a.create_user_hook(&odd, &who(&dev_a), 1).unwrap_err().code,
        WorkOutlineErrorCode::Invalid
    );

    // Instruction and skill at their limits.
    let mut ins = instruction("op-i", &ctl(limits::MAX_INSTRUCTION_CHARS));
    ins.source = Some(import.clone());
    let ins_id = a
        .create_user_instruction(
            &ins,
            &WorkOutlineActor {
                kind: WorkOutlineActorKind::User,
                ..who(&dev_a)
            },
            1,
        )
        .unwrap();
    let mut sk = skill(
        "op-s",
        vec![
            file(
                &"\"".repeat(limits::MAX_SKILL_PATH_BYTES),
                ctl(limits::MAX_SKILL_FILE_BYTES),
            ),
            SkillFileInput {
                path: "x".into(),
                content: "y".into(),
                executable: true,
            },
        ],
    );
    // A skill name is a directory name, so only its length can be at the limit.
    sk.name = "n".repeat(limits::MAX_SKILL_NAME_CHARS);
    sk.description = ctl(limits::MAX_SKILL_DESCRIPTION_CHARS);
    sk.harnesses = HarnessScope::Only(ids('h'));
    sk.source = Some(import.clone());
    let skill_id = a.put_user_skill(&sk, &who(&dev_a), 1).unwrap();

    let mut server = HashMap::new();
    let mut seq = 0u64;
    server_round(&mut server, &mut seq, &mut [&mut a, &mut b]);

    // Concurrent edits of every mutable field on both devices.
    for (doc, dev, c) in [(&mut a, &dev_a, 'p'), (&mut b, &dev_b, 'q')] {
        doc.update_user_hook(
            &UpdateUserHookParams {
                id: hook_id.clone(),
                enabled: Some(false),
                devices: Some(DeviceScope::Only(ids(c))),
                harnesses: Some(HarnessScope::Only(ids(c))),
                archived: Some(true),
            },
            &who(dev),
            2,
        )
        .unwrap();
        doc.update_user_skill(
            &UpdateUserSkillParams {
                id: skill_id.clone(),
                enabled: Some(false),
                harnesses: Some(HarnessScope::Only(ids(c))),
                archived: Some(true),
            },
            &who(dev),
            2,
        )
        .unwrap();
        doc.update_user_instruction(
            &UpdateUserInstructionParams {
                id: ins_id.clone(),
                text: Some(ctl(limits::MAX_INSTRUCTION_CHARS - 1)),
                archived: Some(true),
                ..Default::default()
            },
            &WorkOutlineActor {
                kind: WorkOutlineActorKind::User,
                ..who(dev)
            },
            2,
        )
        .unwrap();
    }
    server_round(&mut server, &mut seq, &mut [&mut a, &mut b]);
    assert_server_reseeds_fit(&server);

    // Server reset: both re-seed every merged row with its clocks.
    for doc in [&mut a, &mut b] {
        let _ = doc.apply_state(0, true, 0, Vec::new());
    }
    server.clear();
    seq = 0;
    server_round(&mut server, &mut seq, &mut [&mut a, &mut b]);
    assert_server_reseeds_fit(&server);
    let mut fresh = RegistryDoc::new("dev-c");
    let _ = fresh.apply_state(seq, true, 0, server.values().cloned().collect());
    assert_eq!(fresh.user_hooks(), a.user_hooks());
    assert_eq!(fresh.user_instructions(true), a.user_instructions(true));
    let skills = fresh.user_skills();
    assert!(skills[0].complete);
    assert_eq!(skills, a.user_skills());
}

/// Review fix 3: a retried create (same operation id, same inputs) after a
/// later edit writes nothing, so it never undoes the edit.
#[test]
fn user_config_retried_create_after_an_edit_is_a_no_op() {
    let mut a = RegistryDoc::new("dev-a");
    let mut b = RegistryDoc::new("dev-b");
    let p = instruction("op-1", "First wording");
    let id = a.create_user_instruction(&p, &user("dev-a"), 1).unwrap();
    let h = hook("op-h");
    let hook_id = a.create_user_hook(&h, &user("dev-a"), 1).unwrap();
    let sp = skill("op-s", vec![file("a.md", "v1".into())]);
    let skill_id = a.put_user_skill(&sp, &user("dev-a"), 1).unwrap();
    let mut server = HashMap::new();
    let mut seq = 0u64;
    server_round(&mut server, &mut seq, &mut [&mut a, &mut b]);

    // Edits on the other device.
    b.update_user_instruction(
        &UpdateUserInstructionParams {
            id: id.clone(),
            text: Some("Edited".into()),
            ..Default::default()
        },
        &user("dev-b"),
        5,
    )
    .unwrap();
    b.update_user_hook(
        &UpdateUserHookParams {
            id: hook_id.clone(),
            enabled: Some(false),
            ..Default::default()
        },
        &user("dev-b"),
        5,
    )
    .unwrap();
    let mut edit = skill("op-s2", vec![file("a.md", "v2".into())]);
    edit.id = Some(skill_id.clone());
    b.put_user_skill(&edit, &user("dev-b"), 5).unwrap();
    server_round(&mut server, &mut seq, &mut [&mut a, &mut b]);

    // Retries on the creating device write nothing.
    let pending = a.pending_len();
    assert_eq!(
        a.create_user_instruction(&p, &user("dev-a"), 9).unwrap(),
        id
    );
    assert_eq!(a.create_user_hook(&h, &user("dev-a"), 9).unwrap(), hook_id);
    assert_eq!(a.put_user_skill(&sp, &user("dev-a"), 9).unwrap(), skill_id);
    assert_eq!(
        b.put_user_skill(&edit, &user("dev-b"), 9).unwrap(),
        skill_id
    );
    assert_eq!(a.pending_len(), pending);
    assert_eq!(b.pending_len(), 0);
    server_round(&mut server, &mut seq, &mut [&mut a, &mut b]);
    for doc in [&a, &b] {
        assert_eq!(doc.user_instructions(false)[0].text, "Edited");
        assert!(!doc.user_hooks()[0].enabled);
        assert_eq!(doc.user_skills()[0].files[0].content.as_deref(), Some("v2"));
    }
    // A different create under the same operation id is still a conflict.
    assert_eq!(
        a.create_user_instruction(&instruction("op-1", "Other"), &user("dev-a"), 9)
            .unwrap_err()
            .code,
        WorkOutlineErrorCode::OperationConflict
    );
}

/// Review fix 4: concurrent appends tie on one order key; later placement
/// between the tied rows re-keys the list instead of failing.
#[test]
fn user_config_tied_order_keys_still_place() {
    let mut a = RegistryDoc::new("dev-a");
    let mut b = RegistryDoc::new("dev-b");
    a.create_user_instruction(&instruction("op-a", "From A"), &user("dev-a"), 1)
        .unwrap();
    b.create_user_instruction(&instruction("op-b", "From B"), &user("dev-b"), 1)
        .unwrap();
    let mut server = HashMap::new();
    let mut seq = 0u64;
    server_round(&mut server, &mut seq, &mut [&mut a, &mut b]);
    let list = a.user_instructions(false);
    assert_eq!(list.len(), 2);
    assert_eq!(
        list[0].order_key, list[1].order_key,
        "concurrent appends tie"
    );
    let (lo, hi) = (list[0].id.clone(), list[1].id.clone());

    // Insert between the tied rows, then move one between the others.
    let mut p = instruction("op-mid", "Middle");
    p.before_id = Some(hi.clone());
    let mid = a.create_user_instruction(&p, &user("dev-a"), 2).unwrap();
    server_round(&mut server, &mut seq, &mut [&mut a, &mut b]);
    b.update_user_instruction(
        &UpdateUserInstructionParams {
            id: lo.clone(),
            reorder: Some(ReorderParams {
                after_id: Some(mid.clone()),
                before_id: None,
            }),
            ..Default::default()
        },
        &user("dev-b"),
        3,
    )
    .unwrap();
    server_round(&mut server, &mut seq, &mut [&mut a, &mut b]);
    let list = a.user_instructions(false);
    assert_eq!(list, b.user_instructions(false));
    let ids: Vec<_> = list.iter().map(|i| i.id.clone()).collect();
    assert_eq!(ids.len(), 3);
    assert_eq!(ids[0], mid);
    assert!(list.windows(2).all(|w| w[0].order_key <= w[1].order_key));
}

/// The actor rule answers first at every public entry point this change
/// adds (the `RegistryDoc` user-config methods; no RPC is wired yet), even
/// when every other input is invalid too.
#[test]
fn user_config_refusal_runs_before_validation_at_every_entry_point() {
    let mut doc = RegistryDoc::new("dev-a");
    let agent = actor(WorkOutlineActorKind::Agent, "dev-a");
    let system = actor(WorkOutlineActorKind::System, "dev-a");
    let unauthorized = |r: Result<(), WorkOutlineError>| {
        assert_eq!(r.unwrap_err().code, WorkOutlineErrorCode::Unauthorized);
    };
    for who in [&agent, &system] {
        // Empty operation id and empty text.
        unauthorized(
            doc.create_user_instruction(&instruction("", ""), who, 1)
                .map(drop),
        );
        // A missing id with an over-long edit.
        unauthorized(doc.update_user_instruction(
            &UpdateUserInstructionParams {
                id: "missing".into(),
                text: Some("y".repeat(limits::MAX_INSTRUCTION_CHARS + 1)),
                ..Default::default()
            },
            who,
            1,
        ));
    }
    // Skills and hooks: agents are refused before paths, sizes and ids.
    let mut bad = skill(
        "",
        vec![file("../x", "z".repeat(limits::MAX_SKILL_FILE_BYTES + 1))],
    );
    bad.id = Some("missing".into());
    unauthorized(doc.put_user_skill(&bad, &agent, 1).map(drop));
    unauthorized(doc.update_user_skill(
        &UpdateUserSkillParams {
            id: "missing".into(),
            ..Default::default()
        },
        &agent,
        1,
    ));
    let mut h = hook("");
    h.command = String::new();
    h.devices = Some(DeviceScope::Only(vec![]));
    unauthorized(doc.create_user_hook(&h, &agent, 1).map(drop));
    unauthorized(doc.update_user_hook(
        &UpdateUserHookParams {
            id: "missing".into(),
            ..Default::default()
        },
        &agent,
        1,
    ));
    assert_eq!(doc.pending_len(), 0);
}

/// Mixed versions with chunked skill rows: a peer without `user-config-v1`
/// receives a chunked skill, does its own writes, survives a server reset
/// and re-seeds; a new peer then reads the same complete revision.
#[test]
fn user_config_mixed_version_keeps_chunked_skills_whole() {
    let mut a = RegistryDoc::new("dev-a");
    let mut old = RegistryDoc::new("dev-old");
    let long = "é".repeat(60_000);
    let id = a
        .put_user_skill(
            &skill(
                "op-1",
                vec![file("SKILL.md", long.clone()), file("b.md", "b".into())],
            ),
            &user("dev-a"),
            1,
        )
        .unwrap();
    let revision = a.user_skills()[0].revision.clone();
    assert!(
        a.overlay_rows(KIND_USER_SKILL_FILES).len() > 3,
        "the long file is chunked"
    );
    let mut server = HashMap::new();
    let mut seq = 0u64;
    server_round(&mut server, &mut seq, &mut [&mut a, &mut old]);

    // The old peer's own writes, including a bulk delete path.
    old.upsert_space(&space("space-1", "dev-old", "/tmp/s"))
        .unwrap();
    old.delete_space("space-1").unwrap();
    server_round(&mut server, &mut seq, &mut [&mut a, &mut old]);

    // Server reset; only the old peer is online to re-seed.
    let _ = old.apply_state(0, true, 0, Vec::new());
    server.clear();
    seq = 0;
    server_round(&mut server, &mut seq, &mut [&mut old]);
    assert_server_reseeds_fit(&server);

    let mut b = RegistryDoc::new("dev-b");
    let _ = b.apply_state(seq, true, 0, server.values().cloned().collect());
    let skills = b.user_skills();
    assert_eq!(skills.len(), 1);
    assert_eq!(skills[0].id, id);
    assert_eq!(skills[0].revision, revision);
    assert!(skills[0].complete);
    let f = skills[0]
        .files
        .iter()
        .find(|f| f.path == "SKILL.md")
        .unwrap();
    assert_eq!(f.content.as_deref(), Some(long.as_str()));
    // Continuation rows carry provenance (review fix 5).
    for row in server.values().filter(|r| r.kind == KIND_USER_SKILL_FILES) {
        for key in ["createdBy", "createdAt", "updatedAt", "source", "revision"] {
            assert!(row.fields.contains_key(key), "{} lacks {key}", row.id);
        }
    }
}

/// Review round 2, A/B/C: B's replacement goes out in several batches. A
/// has B's files but not B's skill row or put record when it saves its own
/// replacement. Whichever revision wins, it is complete on every device and
/// no file of the winner was deleted.
#[test]
fn user_config_interleaved_batches_never_delete_a_winning_revision() {
    for b_wins in [true, false] {
        let mut a = RegistryDoc::new("dev-a");
        let mut b = RegistryDoc::new("dev-b");
        let id = a
            .put_user_skill(
                &skill("op-0", vec![file("0.md", "zero".into())]),
                &user("dev-a"),
                1,
            )
            .unwrap();
        let mut server = HashMap::new();
        let mut seq = 0u64;
        server_round(&mut server, &mut seq, &mut [&mut a, &mut b]);

        if b_wins {
            run_ahead(&mut b);
        } else {
            run_ahead(&mut a);
        }
        let mut pb = skill("op-b", big_files("b", 8));
        pb.id = Some(id.clone());
        b.put_user_skill(&pb, &user("dev-b"), 10).unwrap();
        let b_rev = b.user_skills()[0].revision.clone();
        let batches = b.take_pushable().len();
        b.mark_disconnected();
        assert!(batches >= 2, "a 1 MiB skill spans batches ({batches})");
        // Only B's first batch (files only) reaches the server and A.
        push_first(&mut server, &mut seq, &mut b, 1, &mut [&mut a]);
        let has_b_rows = a
            .overlay_rows(KIND_USER_SKILL_FILES)
            .iter()
            .any(|r| field::<String>(r, "revision").as_deref() == Some(b_rev.as_str()));
        assert!(has_b_rows, "A holds some of B's rows");
        assert_ne!(
            a.user_skills()[0].revision,
            b_rev,
            "B's skill row has not arrived"
        );

        let mut pa = skill("op-a", vec![file("a.md", "from a".into())]);
        pa.id = Some(id.clone());
        a.put_user_skill(&pa, &user("dev-a"), 11).unwrap();
        // A's put deletes none of B's rows.
        for batch in a.take_pushable() {
            for op in batch.ops.iter().filter(|o| o.op == OpKind::Delete) {
                let row = a.authoritative.get(&op.kind).and_then(|m| m.get(&op.id));
                let rev = row.and_then(|r| field::<String>(r, "revision"));
                assert_ne!(
                    rev.as_deref(),
                    Some(b_rev.as_str()),
                    "deleted B's {}",
                    op.id
                );
            }
        }
        a.mark_disconnected();
        server_round(&mut server, &mut seq, &mut [&mut a, &mut b]);
        server_round(&mut server, &mut seq, &mut [&mut a, &mut b]);

        let skills = a.user_skills();
        assert_eq!(skills, b.user_skills());
        let s = &skills[0];
        assert!(s.complete, "b_wins={b_wins}: the winner is whole");
        if b_wins {
            assert_eq!(s.revision, b_rev);
            assert_eq!(s.files.len(), 8);
        } else {
            assert_eq!(s.files.len(), 1);
            assert_eq!(s.files[0].content.as_deref(), Some("from a"));
        }
        assert_server_reseeds_fit(&server);

        // The next put removes the loser once it is provably superseded.
        let mut pc = skill("op-c", vec![file("c.md", "c".into())]);
        pc.id = Some(id);
        b.put_user_skill(&pc, &user("dev-b"), 20).unwrap();
        server_round(&mut server, &mut seq, &mut [&mut a, &mut b]);
        assert!(a.user_skills()[0].complete);
        assert_eq!(file_rows(&a).len(), 1, "b_wins={b_wins}");
    }
}

/// Review round 2, B: a chunk row that does not name its file, index and
/// revision, or a file whose size disagrees, reads as incomplete.
#[test]
fn user_config_reader_checks_chunks_and_sizes() {
    let mut doc = RegistryDoc::new("dev-a");
    let long = "é".repeat(20_000);
    doc.put_user_skill(&skill("op-1", vec![file("a.md", long)]), &user("dev-a"), 1)
        .unwrap();
    assert!(doc.user_skills()[0].complete);
    let rows: Vec<RegistryRow> = doc
        .overlay_rows(KIND_USER_SKILL_FILES)
        .into_iter()
        .chain(doc.overlay_rows(KIND_USER_SKILLS))
        .collect();
    let tamper = |edit: &dyn Fn(&mut RegistryRow)| {
        let mut rows = rows.clone();
        for r in &mut rows {
            edit(r);
        }
        let mut other = RegistryDoc::new("dev-x");
        let _ = other.apply_rows(1, rows);
        other.user_skills()[0].complete
    };
    assert!(tamper(&|_| {}));
    assert!(!tamper(&|r| {
        if r.fields.contains_key("chunkOf") {
            r.fields.insert("chunkIndex".into(), json!(9));
        }
    }));
    assert!(!tamper(&|r| {
        if r.fields.contains_key("chunkOf") {
            r.fields.insert("revision".into(), json!("other"));
        }
    }));
    assert!(!tamper(&|r| {
        if r.fields.contains_key("path") {
            r.fields.insert("chunkCount".into(), json!(1));
        }
    }));
    assert!(!tamper(&|r| {
        if r.fields.contains_key("path") {
            r.fields.insert("size".into(), json!(1));
        }
    }));
}

/// Review round 2, E: after concurrent replacements, retrying either
/// operation writes nothing, even once a later put superseded it.
#[test]
fn user_config_replacement_replay_after_concurrent_puts_is_a_no_op() {
    let mut a = RegistryDoc::new("dev-a");
    let mut b = RegistryDoc::new("dev-b");
    let id = a
        .put_user_skill(
            &skill("op-0", vec![file("0.md", "zero".into())]),
            &user("dev-a"),
            1,
        )
        .unwrap();
    let mut server = HashMap::new();
    let mut seq = 0u64;
    server_round(&mut server, &mut seq, &mut [&mut a, &mut b]);

    let mut pa = skill("op-a", vec![file("a.md", "from a".into())]);
    pa.id = Some(id.clone());
    let mut pb = skill("op-b", vec![file("b.md", "from b".into())]);
    pb.id = Some(id.clone());
    a.put_user_skill(&pa, &user("dev-a"), 10).unwrap();
    b.put_user_skill(&pb, &user("dev-b"), 10).unwrap();
    server_round(&mut server, &mut seq, &mut [&mut a, &mut b]);
    let winner = a.user_skills()[0].clone();
    assert!(winner.complete);

    // Each device retries both operations (a retry may run anywhere).
    for doc in [&mut a, &mut b] {
        assert_eq!(doc.put_user_skill(&pa, &user("dev-a"), 30).unwrap(), id);
        assert_eq!(doc.put_user_skill(&pb, &user("dev-b"), 30).unwrap(), id);
        assert_eq!(doc.pending_len(), 0);
    }
    assert_eq!(a.user_skills()[0], winner);

    // While its record is live, different inputs under a used operation id
    // conflict.
    let mut changed = pa.clone();
    changed.name = "renamed".into();
    assert_eq!(
        a.put_user_skill(&changed, &user("dev-a"), 60)
            .unwrap_err()
            .code,
        WorkOutlineErrorCode::OperationConflict
    );

    // A later put supersedes both; the retries still write nothing.
    let mut pc = skill("op-c", vec![file("c.md", "newest".into())]);
    pc.id = Some(id.clone());
    a.put_user_skill(&pc, &user("dev-a"), 40).unwrap();
    server_round(&mut server, &mut seq, &mut [&mut a, &mut b]);
    for doc in [&mut a, &mut b] {
        assert_eq!(doc.put_user_skill(&pa, &user("dev-a"), 50).unwrap(), id);
        assert_eq!(doc.put_user_skill(&pb, &user("dev-b"), 50).unwrap(), id);
        assert_eq!(doc.pending_len(), 0);
        let s = &doc.user_skills()[0];
        assert_eq!(s.files[0].content.as_deref(), Some("newest"));
    }
    // Once its record is superseded (a tombstone keeps no fields) a reused
    // operation id is still a no-op, whatever its inputs.
    let mut changed = pa.clone();
    changed.name = "renamed".into();
    assert_eq!(a.put_user_skill(&changed, &user("dev-a"), 60).unwrap(), id);
    assert_eq!(a.pending_len(), 0);
}
