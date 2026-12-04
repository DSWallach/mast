//! B2b: the small world materialized into real repos and engine stores, the
//! snapshot hash, the template and reset.
#![cfg(any(target_os = "macos", target_os = "linux"))]
#![allow(clippy::disallowed_methods)]
#[cfg(test)]
#[path = "../../../test_support/isolation.rs"]
mod test_isolation;

use std::path::PathBuf;

use mast_ui_driver::environment::ScratchDirectories;
use mast_ui_driver::materialize::{self, main_repo, snapshot_hash, worktree_path};
use mast_ui_driver::template::Template;
use mast_ui_driver::world::SmallWorld;

static ISOLATED_TEST: std::sync::Mutex<()> = std::sync::Mutex::new(());

#[test]
fn engine_open_rejects_unguarded_process() {
    for spoofed in [false, true] {
        let mut command = std::process::Command::new(std::env::current_exe().unwrap());
        command
            .args([
                "--ignored",
                "--exact",
                "unguarded_engine_open",
                "--nocapture",
            ])
            .env_clear()
            .env("HOME", account());
        if spoofed {
            command
                .env("MAST_SOAK", "1")
                .env("MAST_SOAK_SHIM_DIR", "/nonexistent/mast-driver-shims")
                .env("PATH", "/usr/bin:/bin");
        }
        let output = command.output().unwrap();
        assert!(
            output.status.success(),
            "unguarded engine rejection test failed"
        );
    }
}

#[test]
#[ignore = "launched with a cleared environment by engine_open_rejects_unguarded_process"]
fn unguarded_engine_open() {
    let dir = tempfile::tempdir().unwrap();
    let error = match materialize::open_core(dir.path()) {
        Ok(_) => panic!("unguarded engine unexpectedly started"),
        Err(error) => error,
    };
    assert!(error.contains("MAST_SOAK=1") || error.contains("soak guard"));
    assert!(!dir.path().join("profiles").exists());
}

#[test]
fn driver_requires_external_import_switch() {
    if run_isolated("driver_requires_external_import_switch", false) {
        return;
    }
    let output = std::process::Command::new("/usr/bin/env")
        .args(["-u", "MAST_DISABLE_EXTERNAL_IMPORT"])
        .arg(std::env::current_exe().unwrap())
        .args(["--ignored", "--exact", "engine_open_without_import_switch"])
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "engine accepted a missing importer switch"
    );
}

#[test]
#[ignore = "launched inside the sandbox without the importer switch"]
fn engine_open_without_import_switch() {
    let scratch = ScratchDirectories::from_env().unwrap();
    let error = match materialize::open_core(scratch.data()) {
        Ok(_) => panic!("engine unexpectedly started without importer switch"),
        Err(error) => error,
    };
    assert!(error.contains("MAST_DISABLE_EXTERNAL_IMPORT=1"));
    assert!(!scratch.data().join("profiles").exists());
}

#[test]
fn driver_disables_external_session_import() {
    if run_isolated("driver_disables_external_session_import", false) {
        return;
    }
    assert_eq!(
        std::env::var("MAST_DISABLE_EXTERNAL_IMPORT").as_deref(),
        Ok("1")
    );
    let scratch = ScratchDirectories::create(&account()).unwrap();
    let runtime = rt();
    runtime.block_on(async {
        let core = materialize::open_core(scratch.data()).unwrap();
        let importer = &core.external_import;
        let disabled = |error: Option<mast_engine::EngineError>| {
            assert!(error.is_some_and(|error| {
                error
                    .to_string()
                    .contains("external session import is disabled")
            }));
        };
        disabled(importer.scan().err());
        disabled(importer.import("fixture", "fixture", scratch.root()).err());
        disabled(importer.sync("fixture").err());
        disabled(importer.sync_stale_imports().err());
        disabled(importer.repair_missing_timestamps().err());
        disabled(importer.repair_missing_config().err());
        disabled(importer.repair_missing_titles(&core.context_usage).err());
        disabled(importer.repair_junk_imports().err());
        disabled(importer.repair_scheduled_tasks().err());
        disabled(importer.backfill_scheduled_source_files().err());
        disabled(importer.repair_missing_links(&core.context_usage).err());
        assert!(importer.transcript_path_for("fixture").unwrap().is_none());
        disabled(importer.auto_adopt_external_sessions().err());
        disabled(importer.bulk_import_from_session_canvas(|_| {}).err());
        core.shutdown().await;
    });
    assert!(
        !scratch
            .data()
            .join("profiles/local/external_import_cursors")
            .exists()
    );
    finish(scratch);
}

/// Engine startup must always be guarded: otherwise background import can
/// inspect the account's real agent sessions while a fixture is being built.
fn run_isolated(name: &str, private_shape: bool) -> bool {
    if std::env::var_os("MAST_DRIVER_ROOT").is_some() {
        return false;
    }
    let _guard = ISOLATED_TEST.lock().unwrap();
    let home = PathBuf::from(std::env::var_os("MAST_TEST_ORIGINAL_HOME").unwrap_or_else(|| account().into_os_string()));
    let scratch = ScratchDirectories::create(&home).unwrap();
    if private_shape {
        let source = std::env::var_os("MAST_UI_DRIVER_SHAPE").expect("shape path required");
        std::fs::copy(source, scratch.root().join("shape.json")).unwrap();
    }
    let executable = std::env::current_exe().unwrap();
    let mut args = vec!["--exact", name, "--nocapture", "--test-threads=1"];
    if private_shape {
        args.push("--ignored");
    }
    let args: Vec<&std::ffi::OsStr> = args.iter().map(std::ffi::OsStr::new).collect();
    let output = scratch.run_isolated(&home, &executable, &args).unwrap();
    print!("{}", String::from_utf8_lossy(&output.stdout));
    eprint!("{}", String::from_utf8_lossy(&output.stderr));
    finish(scratch);
    assert!(
        output.status.success(),
        "isolated world test failed: {}",
        output.status
    );
    true
}

fn account() -> PathBuf {
    // Never touched: only used to prove the scratch root does not overlap it.
    PathBuf::from(std::env::var_os("HOME").expect("HOME"))
}

fn rt() -> tokio::runtime::Runtime {
    tokio::runtime::Builder::new_multi_thread()
        .worker_threads(2)
        .enable_all()
        .build()
        .unwrap()
}

fn finish(scratch: ScratchDirectories) {
    // The scratch root is a mktemp directory this test created.
    for attempt in 0..20 {
        match std::fs::remove_dir_all(scratch.root()) {
            Ok(()) => return,
            Err(error) if attempt < 19 && error.kind() == std::io::ErrorKind::DirectoryNotEmpty => {
                std::thread::sleep(std::time::Duration::from_millis(100));
            }
            Err(error) => panic!("could not remove driver scratch: {error}"),
        }
    }
}

#[test]
fn medium_world_materializes() {
    if run_isolated("medium_world_materializes", false) {
        return;
    }
    let rt = rt();
    let scratch = ScratchDirectories::create(&account()).unwrap();
    let shape = mast_ui_driver::shape::WorldShape::medium();
    let world = SmallWorld::shaped(1, "medium", &shape).unwrap();
    let started = std::time::Instant::now();
    rt.block_on(async {
        materialize::materialize(&scratch, &world).await.unwrap();
        let core = materialize::open_core(scratch.data()).unwrap();
        let chats = core.workspace.read_chats().unwrap();
        assert_eq!(chats.len(), shape.chats);
        assert_eq!(
            chats.iter().filter(|chat| chat.archived).count(),
            shape.archived_chats
        );
        let links: usize = chats
            .iter()
            .map(|chat| core.workspace.chat_pr_links(&chat.id).unwrap().len())
            .sum();
        assert_eq!(links, shape.chat_pr_links);
        for (number, state) in [(1, "open"), (2, "closed"), (3, "merged")] {
            let url = format!("https://github.com/fixture/repository/pull/{number}");
            let item_pr = core
                .pr_ticket_cache
                .request_pr_url(&url)
                .flatten()
                .expect("fixture item PR resolved");
            assert_eq!(item_pr.state, state);
            let link = mast_proto::ChatPrLink {
                url,
                source: mast_proto::ChatLinkSource::Manual,
            };
            let chat_pr = core
                .pr_ticket_cache
                .status_for_links(None, None, &[link], None);
            assert_eq!(chat_pr.pr_links[0].detail.as_ref().unwrap().state, state);
        }
        let service = mast_engine::work_outline::WorkOutlineService::new(core.workspace.clone());
        let snapshots: Vec<_> = world
            .spaces
            .iter()
            .map(|space| service.snapshot(&space.id))
            .collect();
        assert_eq!(
            snapshots
                .iter()
                .map(|snapshot| snapshot.items.len())
                .sum::<usize>(),
            shape.pending_items + shape.active_items + shape.completed_items
        );
        assert_eq!(
            snapshots
                .iter()
                .map(|snapshot| snapshot.external_references.len())
                .sum::<usize>(),
            shape.item_pr_refs
        );
        assert_eq!(
            snapshots
                .iter()
                .flat_map(|snapshot| &snapshot.user_action_requests)
                .filter(|request| request.is_open())
                .count(),
            shape.open_requests
        );
        assert_eq!(
            snapshots
                .iter()
                .flat_map(|snapshot| &snapshot.user_action_requests)
                .filter(|request| !request.is_open())
                .count(),
            shape.resolved_requests
        );
        assert_eq!(
            world
                .spaces
                .iter()
                .map(|space| core.workspace.friction_reports(&space.id).len())
                .sum::<usize>(),
            shape.friction_reports
        );
        core.shutdown().await;
    });
    eprintln!("medium materialization: {:?}", started.elapsed());
    finish(scratch);
}

#[test]
fn synthetic_scale_world_matches_shape_and_hash() {
    if run_isolated("synthetic_scale_world_matches_shape_and_hash", false) {
        return;
    }
    let mut shape = mast_ui_driver::shape::WorldShape::medium();
    shape.spaces = 3;
    shape.repositories = 3;
    shape.worktrees_per_repository_max = 3;
    shape.worktrees_per_repository_median = 2;
    shape.chats_per_space_max = 3;
    shape.chats_per_space_median = 2;
    shape.chats = 6;
    shape.archived_chats = 1;
    shape.pending_items = 3;
    shape.active_items = 3;
    shape.completed_items = 3;
    shape.outline_depth = 3;
    shape.chat_pr_links = 4;
    shape.item_pr_refs = 3;
    shape.open_requests = 2;
    shape.resolved_requests = 1;
    shape.friction_reports = 2;
    shape.messages_per_chat_median = 2;
    shape.messages_per_chat_p90 = 5;
    shape.branches_per_repository_max = 4;
    shape.branches_per_repository_median = 3;
    let runtime = rt();
    let hash_for = || {
        let world = SmallWorld::shaped(9, "scale", &shape).unwrap();
        let scratch = ScratchDirectories::create(&account()).unwrap();
        let hash = runtime.block_on(async {
            materialize::materialize(&scratch, &world).await.unwrap();
            let core = materialize::open_core(scratch.data()).unwrap();
            let service =
                mast_engine::work_outline::WorkOutlineService::new(core.workspace.clone());
            let snapshots: Vec<_> = world
                .spaces
                .iter()
                .map(|s| service.snapshot(&s.id))
                .collect();
            let chats = core.workspace.read_chats().unwrap();
            assert_eq!(chats.len(), shape.chats);
            let mut messages: Vec<_> = chats.iter().map(|chat| core.doc_host.open(&chat.id).unwrap().doc().read_entries().unwrap().len()).collect();
            messages.sort_unstable();
            assert_eq!(messages[messages.len() / 2], shape.messages_per_chat_median);
            assert_eq!(messages[((messages.len() - 1) * 9).div_ceil(10)], shape.messages_per_chat_p90);
            assert_eq!(
                chats.iter().filter(|c| c.archived).count(),
                shape.archived_chats
            );
            assert_eq!(
                chats
                    .iter()
                    .map(|c| core.workspace.chat_pr_links(&c.id).unwrap().len())
                    .sum::<usize>(),
                shape.chat_pr_links
            );
            assert_eq!(snapshots.iter().map(|s| s.items.len()).sum::<usize>(), 9);
            for (status, expected) in [
                (mast_proto::WorkItemStatus::Pending, shape.pending_items),
                (mast_proto::WorkItemStatus::Active, shape.active_items),
                (mast_proto::WorkItemStatus::Completed, shape.completed_items),
            ] {
                assert_eq!(
                    snapshots
                        .iter()
                        .flat_map(|s| &s.items)
                        .filter(|item| item.status == status)
                        .count(),
                    expected
                );
            }
            assert_eq!(
                snapshots
                    .iter()
                    .flat_map(|s| &s.items)
                    .map(|item| item.depth as usize + 1)
                    .max()
                    .unwrap(),
                shape.outline_depth
            );
            assert_eq!(
                snapshots
                    .iter()
                    .map(|s| s.external_references.len())
                    .sum::<usize>(),
                shape.item_pr_refs
            );
            assert_eq!(
                snapshots
                    .iter()
                    .flat_map(|s| &s.user_action_requests)
                    .filter(|r| r.is_open())
                    .count(),
                shape.open_requests
            );
            assert_eq!(
                snapshots
                    .iter()
                    .flat_map(|s| &s.user_action_requests)
                    .filter(|r| !r.is_open())
                    .count(),
                shape.resolved_requests
            );
            assert_eq!(
                world
                    .spaces
                    .iter()
                    .map(|s| core.workspace.friction_reports(&s.id).len())
                    .sum::<usize>(),
                shape.friction_reports
            );
            let hash = snapshot_hash(&scratch, &world, &core).unwrap();
            core.shutdown().await;
            hash
        });
        let mut worktree_counts = Vec::new();
        let mut branch_counts = Vec::new();
        for repo in 0..shape.repositories {
            let cwd = scratch.repositories().join(format!("repository-{repo}"));
            let worktrees = scratch
                .git(&cwd, &["worktree", "list", "--porcelain"], &[])
                .unwrap();
            worktree_counts.push(
                String::from_utf8_lossy(&worktrees.stdout)
                    .lines()
                    .filter(|line| line.starts_with("worktree "))
                    .count()
            );
            let branches = scratch
                .git(
                    &cwd,
                    &["for-each-ref", "--format=%(refname)", "refs/heads/"],
                    &[],
                )
                .unwrap();
            branch_counts.push(String::from_utf8_lossy(&branches.stdout).lines().count());
        }
        worktree_counts.sort_unstable();
        branch_counts.sort_unstable();
        assert_eq!(worktree_counts[worktree_counts.len() / 2], shape.worktrees_per_repository_median);
        assert_eq!(*worktree_counts.last().unwrap(), shape.worktrees_per_repository_max);
        assert_eq!(branch_counts[branch_counts.len() / 2], shape.branches_per_repository_median);
        assert_eq!(*branch_counts.last().unwrap(), shape.branches_per_repository_max);
        finish(scratch);
        hash
    };
    assert_eq!(hash_for(), hash_for());
}

#[test]
#[ignore = "requires a private shape file"]
fn private_scale_world_materializes() {
    if run_isolated("private_scale_world_materializes", true) {
        return;
    }
    let path = PathBuf::from(std::env::var_os("MAST_DRIVER_ROOT").unwrap()).join("shape.json");
    let shape: mast_ui_driver::shape::WorldShape =
        serde_json::from_slice(&std::fs::read(path).unwrap()).unwrap();
    let world = SmallWorld::shaped(1, "scale", &shape).unwrap();
    let scratch = ScratchDirectories::create(&account()).unwrap();
    let runtime = rt();
    let started = std::time::Instant::now();
    runtime
        .block_on(materialize::materialize(&scratch, &world))
        .unwrap();
    eprintln!("scale materialization: {:?}", started.elapsed());
    finish(scratch);
}

#[test]
fn same_seed_same_hash_different_seed_different_hash() {
    if run_isolated("same_seed_same_hash_different_seed_different_hash", false) {
        return;
    }
    let rt = rt();
    let hash_for = |seed: u64| {
        let scratch = ScratchDirectories::create(&account()).unwrap();
        let world = SmallWorld::small(seed);
        let hash = rt.block_on(async {
            materialize::materialize(&scratch, &world).await.unwrap();
            let core = materialize::open_core(scratch.data()).unwrap();
            let hash = snapshot_hash(&scratch, &world, &core).unwrap();
            if std::env::var_os("MAST_DRIVER_DEBUG_LINES").is_some() {
                for line in materialize::snapshot_lines(&scratch, &world, &core).unwrap() {
                    eprintln!("LINE {line}");
                }
            }
            core.shutdown().await;
            hash
        });
        // Real content: commits, three worktrees (one dirty, one deleted).
        assert!(main_repo(&scratch, &world).join(".git").is_dir());
        assert!(worktree_path(&scratch, "worktree-0").is_dir());
        assert!(
            worktree_path(&scratch, "worktree-1")
                .join("scratch.txt")
                .is_file()
        );
        assert!(!worktree_path(&scratch, "worktree-2").exists());
        let log = scratch
            .git(
                &main_repo(&scratch, &world),
                &["rev-list", "--count", "main"],
                &[],
            )
            .unwrap();
        assert_eq!(String::from_utf8_lossy(&log.stdout).trim(), "4");
        assert!(
            std::fs::read_to_string(scratch.git_log())
                .unwrap()
                .contains("git worktree add")
        );
        finish(scratch);
        hash
    };
    let first = hash_for(7);
    let again = hash_for(7);
    assert_eq!(first, again);
    assert_ne!(first, hash_for(8));
}

#[test]
fn template_clones_and_reset_restores_it() {
    if run_isolated("template_clones_and_reset_restores_it", false) {
        return;
    }
    let rt = rt();
    let scratch = ScratchDirectories::create(&account()).unwrap();
    let world = SmallWorld::small(11);
    let template = rt.block_on(Template::build(&scratch, &world)).unwrap();
    assert!(
        template
            .header()
            .starts_with("preset=small seed=11 template=")
    );

    // Dirty the run: new commit, new file, and an engine write.
    let repo = main_repo(&scratch, &world);
    std::fs::write(repo.join("extra.txt"), "x").unwrap();
    scratch.git(&repo, &["add", "extra.txt"], &[]).unwrap();
    scratch
        .git(&repo, &["commit", "-q", "-m", "extra"], &[])
        .unwrap();
    rt.block_on(async {
        let core = materialize::open_core(scratch.data()).unwrap();
        core.workspace
            .rename_chat(&world.chats[0].id, "renamed")
            .unwrap();
        let changed = snapshot_hash(&scratch, &world, &core).unwrap();
        assert_ne!(changed, template.hash());
        core.shutdown().await;
    });

    template.restore(&scratch).unwrap();
    let again = rt.block_on(async {
        let core = materialize::open_core(scratch.data()).unwrap();
        let hash = snapshot_hash(&scratch, &world, &core).unwrap();
        core.shutdown().await;
        hash
    });
    assert_eq!(again, template.hash());
    assert!(!repo.join("extra.txt").exists());
    // A second restore after more changes is stable too.
    std::fs::write(repo.join("again.txt"), "y").unwrap();
    template.restore(&scratch).unwrap();
    assert!(!repo.join("again.txt").exists());
    finish(scratch);
}

#[test]
fn handoff_directives_seed_reads_provisional_proposed_and_active_and_raises_the_cards() {
    if run_isolated(
        "handoff_directives_seed_reads_provisional_proposed_and_active_and_raises_the_cards",
        false,
    ) {
        return;
    }
    use mast_proto::directives::{
        CompareDirectiveSetsParams, DIRECTIVE_CARD_KEY_PREFIX, DirectiveSource, DirectiveStatus,
    };
    use mast_proto::work_outline_user_actions::UserActionPriority;

    let rt = rt();
    let scratch = ScratchDirectories::create(&account()).unwrap();
    let world = SmallWorld::from_preset(SmallWorld::HANDOFF_DIRECTIVES, 1).unwrap();
    rt.block_on(async {
        materialize::materialize(&scratch, &world).await.unwrap();
        let core = materialize::open_core(scratch.data()).unwrap();
        let space = world.spaces[0].id.as_str();
        let (project_a, project_b) = (
            SmallWorld::HANDOFF_DIRECTIVES_PROJECT_A_ID,
            SmallWorld::HANDOFF_DIRECTIVES_PROJECT_B_ID,
        );
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_millis() as i64;
        let views = core.workspace.directive_views(space, now);
        assert_eq!(views.len(), 16);
        let view = |label: &str| {
            views
                .iter()
                .find(|view| view.label == label)
                .unwrap_or_else(|| panic!("no directive {label}"))
        };
        let label_of = |id: &str| view_label(&views, id);

        // Agent rows that cite a user message in their own chat are approved at once and
        // undoable until the user looks at them (ledger v2).
        for (label, chat) in [
            ("D-10", SmallWorld::HANDOFF_DIRECTIVES_CHAT_A),
            ("D-11", SmallWorld::HANDOFF_DIRECTIVES_CHAT_A),
            ("D-14", SmallWorld::HANDOFF_DIRECTIVES_CHAT_B),
        ] {
            let row = view(label);
            assert_eq!(row.status, DirectiveStatus::Active, "{label}");
            assert!(row.approved && row.undoable && !row.provisional && row.review.is_none(), "{label}");
            let DirectiveSource::UserMessage { chat_id, message_id, content_hash, .. } = &row.source
            else {
                panic!("{label} does not cite a user message");
            };
            assert_eq!(chat_id, &world.chats[chat].id, "{label}");
            assert!(!message_id.is_empty() && content_hash.len() == 64, "{label}");
        }
        // Agent proposals and the system's import row are in force unapproved.
        for label in ["D-12", "D-13", "D-15", "D-16"] {
            assert_eq!(view(label).status, DirectiveStatus::Active, "{label}");
            assert!(view(label).unapproved() && !view(label).provisional, "{label}");
        }
        assert!(matches!(view("D-12").source, DirectiveSource::Agent { .. }));
        assert!(matches!(view("D-16").source, DirectiveSource::Import { .. }));
        // The user's rows are approved and in force.
        for label in ["D-1", "D-2", "D-3", "D-4", "D-7", "D-8", "D-9"] {
            assert_eq!(view(label).status, DirectiveStatus::Active, "{label}");
            assert!(!view(label).provisional && view(label).review.is_some(), "{label}");
        }
        // D-11 replaces D-5, which has copies; D-6 expired; D-3 was edited.
        let replaced = view("D-5");
        assert!(matches!(&replaced.status, DirectiveStatus::Superseded { by, .. } if by == &[view("D-11").id.clone()]));
        assert_eq!(replaced.copies.len(), 2);
        assert!(matches!(view("D-6").status, DirectiveStatus::Expired { .. }));
        assert_eq!(
            view("D-3").text,
            "Use the desktop slots a to f for builds, and slots g and h as overflow."
        );
        assert!(view("D-3").proposed_text.is_some());

        // The project's diff against its approved base: what a card and the hand-off dialog show.
        let revisions = core.workspace.directive_set_revisions(space);
        assert_eq!(revisions.len(), 2);
        assert!(revisions.iter().all(|revision| revision.approved_at.is_some()));
        let base = revisions
            .iter()
            .find(|revision| revision.project_item_id.as_deref() == Some(project_a))
            .unwrap();
        let diff = mast_engine::directives::diff::compare(
            &core.workspace,
            &CompareDirectiveSetsParams {
                space_id: space.to_owned(),
                project_item_id: Some(project_a.to_owned()),
                base_revision_id: Some(base.id.clone()),
                target_revision_id: None,
            },
            now,
        )
        .unwrap();
        let sorted = |mut labels: Vec<String>| {
            labels.sort();
            labels
        };
        assert_eq!(
            sorted(diff.added.iter().map(|id| label_of(id)).collect()),
            ["D-10", "D-11", "D-12", "D-13"]
        );
        assert_eq!(
            sorted(diff.dropped.iter().map(|dropped| dropped.label.clone()).collect()),
            ["D-5", "D-6"]
        );
        assert_eq!(
            diff.changed.iter().map(|changed| changed.label.as_str()).collect::<Vec<_>>(),
            ["D-3"]
        );
        assert_eq!(
            sorted(diff.carried.iter().map(|id| label_of(id)).collect()),
            ["D-1", "D-2", "D-4", "D-7"]
        );

        // One open card per project, A's older than B's so it sorts first in Needs You.
        let inputs = core.workspace.work_outline_inputs(space);
        let snapshot = mast_doc::materialize_work_outline(space, &inputs);
        let cards = |project: &str| {
            let key = format!("{DIRECTIVE_CARD_KEY_PREFIX}{project}");
            snapshot
                .user_action_requests
                .iter()
                .filter(|request| request.is_open() && request.dedupe_key.as_deref() == Some(key.as_str()))
                .collect::<Vec<_>>()
        };
        let (card_a, card_b) = (cards(project_a), cards(project_b));
        assert_eq!((card_a.len(), card_b.len()), (1, 1));
        assert!(card_a[0].created_at < card_b[0].created_at);
        assert_eq!(card_a[0].text, "Hand-off contents: Add search to the sidebar");
        assert_eq!(card_b[0].text, "Hand-off contents: Crash when a worktree is deleted");
        assert_eq!(card_a[0].priority, Some(UserActionPriority::Fyi));
        // A second pass finds the cards as they should be and writes nothing.
        let report =
            mast_engine::directives::card::reconcile_card_space(&core.workspace, space, now);
        assert_eq!(report.writes(), 0, "{report:?}");
        core.shutdown().await;
    });
    finish(scratch);
}

fn view_label(views: &[mast_proto::directives::DirectiveView], id: &str) -> String {
    views
        .iter()
        .find(|view| view.id == id)
        .map(|view| view.label.clone())
        .unwrap_or_else(|| panic!("no directive {id}"))
}
