//! Turn a [`SmallWorld`] into real git repos and real engine stores inside a
//! scratch root, and hash the result logically.
//!
//! Everything is created through the engine's own APIs (workspace host, work
//! outline mutations) and through real git run via the logging shim. Nothing is
//! written outside the scratch root.

use std::path::{Path, PathBuf};
use std::sync::Arc;

use mast_engine::build_jobs::{BuildJobs, BuildJobsConfig, HostProfile, NewJob};
use mast_engine::{EngineCore, EngineProfile, HarnessRegistry, InstanceLock};
use mast_engine::driver_hooks::DriverRuntime;
use mast_proto::directives::{
    DIRECTIVE_CARD_KEY_PREFIX, DirectiveCopyKind, DirectiveDecision, DirectiveDecisionAction, DirectiveKind, DirectiveScope,
    DirectiveSource, ExpireDirectiveParams, ProposeDirectiveParams, RecordDirectiveCopyParams,
    RecordDirectiveSetRevisionParams, ReviewDirectivesParams, limits, text_hash,
};
use mast_proto::{
    ArtifactRegisterParams, ChatConfig, HarnessId, SandboxLevel, ScheduledChat, ScheduledTaskDraft,
    ScheduledTasksRequest, SidebarPinChange, SidebarSectionChange, TaskSchedule, WorkOutlineActor,
    WorkOutlineActorKind, WorkOutlineMutation,
};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};

use crate::environment::ScratchDirectories;
use crate::world::{SmallWorld, WorktreeState};

/// Where a world's repositories live under `repos/`.
pub fn main_repo(scratch: &ScratchDirectories, world: &SmallWorld) -> PathBuf {
    scratch.repositories().join(&world.spaces[0].repository)
}

pub fn worktree_path(scratch: &ScratchDirectories, path: &str) -> PathBuf {
    scratch.repositories().join("worktrees").join(path)
}

fn other(message: impl Into<String>) -> std::io::Error {
    std::io::Error::other(message.into())
}

fn git(
    scratch: &ScratchDirectories,
    cwd: &Path,
    args: &[&str],
    at: i64,
) -> std::io::Result<String> {
    let date = format!("@{} +0000", at / 1000);
    let output = scratch.git(
        cwd,
        args,
        &[("GIT_AUTHOR_DATE", &date), ("GIT_COMMITTER_DATE", &date)],
    )?;
    if !output.status.success() {
        return Err(other(format!(
            "git {args:?}: {}",
            String::from_utf8_lossy(&output.stderr)
        )));
    }
    Ok(String::from_utf8_lossy(&output.stdout).into_owned())
}

/// Create the repo, a few real commits, branches and linked worktrees (some
/// dirty, some deleted).
pub fn materialize_repos(scratch: &ScratchDirectories, world: &SmallWorld) -> std::io::Result<()> {
    let mut repositories: Vec<_> = world.spaces.iter().map(|s| s.repository.as_str()).collect();
    repositories.extend(world.worktrees.iter().map(|w| w.repository.as_str()));
    repositories.sort_unstable();
    repositories.dedup();
    for (repository_index, repository) in repositories.iter().enumerate() {
        let repo = scratch.repositories().join(repository);
        std::fs::create_dir_all(&repo)?;
        let hour = 3_600_000;
        let at = |step: i64| world.clock_ms - 100 * hour + step * hour;
        git(scratch, &repo, &["init", "-q", "-b", "main"], at(0))?;
        let commits = [
            ("README.md", "# Fixture project\n"),
            ("src/lib.rs", "pub fn answer() -> u32 {\n    42\n}\n"),
            ("src/layout.rs", "pub const WIDTH: u32 = 400;\n"),
            ("docs/notes.md", "Notes for the fixture world.\n"),
        ];
        for (step, (path, body)) in commits.iter().enumerate() {
            let file = repo.join(path);
            std::fs::create_dir_all(file.parent().ok_or_else(|| other("no parent"))?)?;
            std::fs::write(&file, body)?;
            git(scratch, &repo, &["add", path], at(step as i64 + 1))?;
            let message = format!("Add {path}");
            git(
                scratch,
                &repo,
                &["commit", "-q", "-m", &message],
                at(step as i64 + 1),
            )?;
        }
        for branch in if world.shape.is_none() {
            vec!["feature/search", "fix/stale-chat"]
        } else {
            vec![]
        } {
            git(scratch, &repo, &["branch", branch], at(10))?;
        }
        std::fs::create_dir_all(scratch.repositories().join("worktrees"))?;
        let target_branches = world.shape.as_ref().map(|shape| {
            if repository_index == 0 {
                shape.branches_per_repository_max
            } else {
                shape.branches_per_repository_median
            }
        });
        if target_branches == Some(0) {
            return Err(other("a repository needs at least one branch"));
        }
        let mut named_branches = 1usize;
        for (index, worktree) in world.worktrees.iter().enumerate() {
            if worktree.repository != *repository {
                continue;
            }
            if worktree.main {
                continue;
            }
            let path = worktree_path(scratch, &worktree.path);
            let path_text = path.to_str().ok_or_else(|| other("non-UTF-8 path"))?;
            if target_branches.is_some_and(|target| named_branches >= target) {
                git(
                    scratch,
                    &repo,
                    &["worktree", "add", "-q", "--detach", path_text],
                    at(20),
                )?;
            } else {
                git(
                    scratch,
                    &repo,
                    &["worktree", "add", "-q", "-b", &worktree.branch, path_text],
                    at(20),
                )?;
                named_branches += 1;
            }
            let step = 30 + index as i64;
            match worktree.state {
                WorktreeState::Clean => {}
                WorktreeState::Dirty => {
                    std::fs::write(path.join("README.md"), "# Fixture project\n\nEdited.\n")?;
                    std::fs::write(path.join("scratch.txt"), "untracked\n")?;
                }
                WorktreeState::Deleted => {
                    // The directory is inside the scratch root this code created.
                    std::fs::remove_dir_all(&path)?;
                }
            }
            let _ = step;
        }
        if let Some(shape) = &world.shape {
            let target = target_branches.expect("shaped world has branch counts");
            let _ = shape;
            for index in 0..target.saturating_sub(named_branches) {
                git(
                    scratch,
                    &repo,
                    &["branch", &format!("fixture-branch-{index}")],
                    at(10),
                )?;
            }
        }
    }
    Ok(())
}

/// The `builds` preset's engine data: a real build queue on this device with one queued job for
/// the first chat (it has a log) and one already cancelled for the second. Nothing ticks the
/// queue, so no command ever runs. The engine the app embeds next serves this queue.
pub fn attach_build_queue(
    data: &Path,
    world: &SmallWorld,
    core: &EngineCore,
) -> Result<(), String> {
    let root = data.join("build-queue-fixture");
    std::fs::create_dir_all(&root).map_err(|e| e.to_string())?;
    let config = BuildJobsConfig::new(root.clone(), vec![HostProfile::local(root.clone())]);
    let jobs = BuildJobs::builder(config)
        .open()
        .map_err(|e| e.to_string())?;
    let enqueue = |chat: usize, label: &str| {
        let chat = &world.chats[chat];
        jobs.enqueue(NewJob {
            op_id: format!("{}:{label}", chat.id),
            chat_id: chat.id.clone(),
            space_id: chat.space_id.clone(),
            device_id: core.device_id.clone(),
            worktree_key: chat.worktree.clone(),
            cwd: root.to_string_lossy().into_owned(),
            argv: ["cargo", "test", "-p", label].map(String::from).to_vec(),
            label: Some(format!("cargo test -p {label}")),
            ..Default::default()
        })
        .map(|enqueued| enqueued.job)
        .map_err(|e| e.to_string())
    };
    let waiting = enqueue(0, "fixture-ui")?;
    std::fs::write(
        &waiting.log_path,
        "fixture log: waiting for a build slot\nfixture log: 1 job ahead\n",
    )
    .map_err(|e| e.to_string())?;
    let dropped = enqueue(1, "fixture-engine")?;
    jobs.cancel(&dropped.id, None).map_err(|e| e.to_string())?;
    mast_engine::driver_hooks::attach_build_jobs(&core.device_id, jobs);
    Ok(())
}

pub fn open_core(data: &Path) -> Result<EngineCore, String> {
    validate_core_path(data)?;
    let lock = InstanceLock::acquire(data).map_err(|error| error.to_string())?;
    open_locked_core(data, lock)
}

fn validate_core_path(data: &Path) -> Result<(), String> {
    crate::preflight()?;
    let scratch = ScratchDirectories::from_env().map_err(|e| e.to_string())?;
    let canonical = data.canonicalize().map_err(|e| e.to_string())?;
    if canonical == scratch.root() || !canonical.starts_with(scratch.root()) {
        return Err("driver engine data must be inside the sandbox scratch root".into());
    }
    Ok(())
}

fn open_locked_core(data: &Path, lock: InstanceLock) -> Result<EngineCore, String> {
    crate::fake_usage::install(data).map_err(|e| e.to_string())?;
    let profile = EngineProfile::local(data).map_err(|e| e.to_string())?;
    EngineCore::assemble_with_profile_locked(
        profile,
        Arc::new(HarnessRegistry::new()),
        HarnessId::Mock,
        None,
        lock,
    )
    .map_err(|e| e.to_string())
}

/// Auxiliary opens in the restart fixture must relinquish their writers and
/// lock before a template is copied or the next headed owner can start.
pub(crate) fn with_temporary_core<T>(
    data: &Path,
    work: impl for<'a> AsyncFnOnce(&'a EngineCore) -> Result<T, String>,
) -> Result<T, String> {
    validate_core_path(data)?;
    let mut executor = DriverRuntime::acquire(data).map_err(|error| error.to_string())?;
    let lock = executor.engine_lock();
    let core = executor.block_on(async { open_locked_core(data, lock) })?;
    let result = executor.block_on(work(&core));
    executor.drain(&core);
    executor.quiesce_store(&core);
    let value = result?;
    executor.persist(&core).map_err(|error| error.to_string())?;
    Ok(value)
}

async fn outline(client: &mast_rpc::RpcClient, params: Value) -> Result<Value, String> {
    client
        .call(mast_rpc::methods::WORK_OUTLINE_MUTATE, params)
        .await
        .map_err(|e| e.to_string())
}

/// The `needs-you-ask` preset: chat 0, "Review the workspace", asks a question on item 3, as its agent
/// would with `work_outline_create_user_action_request`. The request id derives from the fixed
/// operation id, so it does not depend on the seed (`NEEDS_YOU_ASK_REQUEST_ID` in the scenario).
fn seed_needs_you_ask(workspace: &mast_engine::WorkspaceHost, world: &SmallWorld) -> Result<(), String> {
    use mast_proto::work_outline_user_actions::{UserActionKind, UserActionPriority};
    use mast_proto::{CreateUserActionRequestParams, UserActionRequestOrigin, WorkOutlineActor, WorkOutlineActorKind};
    let chat = &world.chats[0];
    let actor = WorkOutlineActor {
        kind: WorkOutlineActorKind::Agent,
        device_id: workspace.device_id().to_owned(),
        chat_id: Some(chat.id.clone()),
        message_id: None,
    };
    let mutation = mast_proto::WorkOutlineMutation::CreateUserActionRequest(CreateUserActionRequestParams {
        options: Vec::new(),
        links: Vec::new(),
        facts: Vec::new(),
        kind: Some(UserActionKind::Ask),
        priority: Some(UserActionPriority::Blocking),
        work_item_id: world.items[3].id.clone(),
        origin: UserActionRequestOrigin { chat_id: chat.id.clone(), ..Default::default() },
        text: "Should search match chat titles only, or transcripts too?".into(),
        info: None,
        dedupe_key: Some("needs-you-ask-search-scope".into()),
        operation_id: "needs-you-ask-request".into(),
    });
    workspace.work_outline_mutate(&mutation, &actor, &[]).map(|_| ()).map_err(|e| format!("{e:?}"))
}

/// The `item-model-defaults` preset: one item becomes a project, and the Space gets a Worker model
/// and effort, so the project's Models section has something to inherit and Start Chat has a
/// default to prefill from. Both go through the same mutations the UI sends.
async fn seed_model_defaults(client: &mast_rpc::RpcClient, world: &SmallWorld) -> Result<(), String> {
    let project = &world.items[SmallWorld::ITEM_MODEL_DEFAULTS_PROJECT];
    let mark_project = mast_proto::WorkOutlineMutation::UpdateWorkItem(mast_proto::UpdateWorkItemParams {
        work_item_id: project.id.clone(),
        changes: mast_proto::WorkItemChanges { is_project: Some(true), ..Default::default() },
        operation_id: format!("{}-project", project.operation_id),
    });
    outline(client, serde_json::to_value(mark_project).map_err(|e| e.to_string())?).await?;
    let space_default = mast_proto::WorkOutlineMutation::SetRoleModelDefault(mast_proto::SetRoleModelDefaultParams {
        space_id: project.space_id.clone(),
        work_item_id: None,
        role: mast_proto::LaunchRole::Worker,
        model: Some(mast_proto::FieldSetting::Value(mast_proto::StandingRoleModel {
            harness: "claude-code".into(),
            model: Some("claude-opus-5-5".into()),
        })),
        effort: Some(mast_proto::FieldSetting::Value(mast_proto::ReasoningLevel::High)),
        context_window: None,
        dismissed: mast_proto::FieldPatch::Unchanged,
        operation_id: format!("{}-space-worker-default", world.items[0].operation_id),
    });
    outline(client, serde_json::to_value(space_default).map_err(|e| e.to_string())?).await?;
    Ok(())
}

/// The `model-suggestions` preset: twelve landed Worker runs of Sonnet 5.5 on the project, each with a
/// passing scored outcome, so the engine suggests it over the Space's Opus 5.5 default. The rows go
/// through the ledger's own writer and the two tables the engine reads scored attempts from.
fn seed_model_fit_ledger(store_root: &Path, world: &SmallWorld) -> Result<(), String> {
    use mast_engine::model_fit::{AttemptEnd, ModelFitLedger, RunRecord, RunUsage};
    let project = &world.items[SmallWorld::ITEM_MODEL_DEFAULTS_PROJECT];
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |elapsed| elapsed.as_millis() as i64);
    std::fs::create_dir_all(store_root).map_err(|e| e.to_string())?;
    let ledger = ModelFitLedger::open(store_root).map_err(|e| e.to_string())?;
    let mut records = Vec::new();
    for index in 0..12_i64 {
        let record = RunRecord {
            record_id: mast_proto::derive_id(&format!("suggestion-run-{index}"), "model-fit-attempt"),
            work_item_id: project.id.clone(),
            chat_id: format!("suggestion-chat-{index}"),
            parent_chat_id: None,
            at_start: now - 3_600_000 - index * 60_000,
            at_end: now - 3_000_000 - index * 60_000,
            task_class: mast_proto::TaskClass::default(),
            harness: "claude-code".into(),
            model: Some("claude-sonnet-5-5".into()),
            version: None,
            effort: None,
            tier: None,
            context_window_tokens: Some(200_000),
            peak_context_tokens: Some(40_000),
            usage: Some(RunUsage {
                input: Some(1_000),
                output: Some(500),
                cache_read: None,
                cache_write: None,
                reasoning: None,
                turns: 3,
                tool_calls: 4,
            }),
            end: AttemptEnd::TerminalObserved,
            canary: false,
            experiment_pinned: false,
            link: None,
            launch_role: Some("worker".into()),
        };
        ledger.record_run(&record).map_err(|e| e.to_string())?;
        records.push((record.record_id, record.work_item_id, record.at_end));
    }
    drop(ledger);
    let db = rusqlite::Connection::open(store_root.join("model-fit.sqlite3")).map_err(|e| e.to_string())?;
    for (index, (record_id, work_item_id, at)) in records.iter().enumerate() {
        let outcome_id = format!("suggestion-outcome-{index}");
        db.execute(
            "INSERT INTO model_outcomes(outcome_id,at,task_id,task_class,harness,model,version,tier,result,attribution,canary)
             VALUES(?1,?2,?3,'null','claude-code','claude-sonnet-5-5','',2,'clean_pass','success',0)",
            rusqlite::params![outcome_id, at, work_item_id],
        )
        .map_err(|e| e.to_string())?;
        db.execute(
            "INSERT INTO run_terminal_attempts(attempt_id,record_id,work_item_id,chat_id,project_id,space_id,at,branch,tested_sha,
                terminal_outcome,attribution,scored_outcome_id,harness,model,build,build_revision)
             VALUES(?1,?2,?3,'chat',?4,?5,?6,'b','sha','landed','success',?7,'claude-code','claude-sonnet-5-5','build','rev')",
            rusqlite::params![
                format!("suggestion-attempt-{index}"),
                record_id,
                work_item_id,
                project.id,
                project.space_id,
                at,
                outcome_id
            ],
        )
        .map_err(|e| e.to_string())?;
    }
    Ok(())
}

/// A directive [`seed_directives`] writes: `name` stems its operation id.
struct Proposal<'a> {
    name: &'a str,
    /// The project the directive is scoped to; `None` is the Space root.
    project: Option<&'a str>,
    kind: DirectiveKind,
    topic: &'a str,
    text: &'a str,
    source: Option<DirectiveSource>,
    supersedes: Vec<String>,
}

impl<'a> Proposal<'a> {
    fn rule(name: &'a str, project: Option<&'a str>, topic: &'a str, text: &'a str) -> Self {
        Self {
            name,
            project,
            kind: DirectiveKind::Rule,
            topic,
            text,
            source: None,
            supersedes: Vec::new(),
        }
    }
}

/// Actor-labelled writes to the core's registry. The user RPC client cannot do these: a user's
/// `proposeDirective` is approved at creation, so the rows that must read provisional or proposed
/// (and the system's `import` row) can only come from an agent or system actor.
struct DirectiveSeed<'a> {
    core: &'a EngineCore,
    space_id: &'a str,
}

impl DirectiveSeed<'_> {
    fn actor(&self, kind: WorkOutlineActorKind, chat_id: Option<&str>) -> WorkOutlineActor {
        WorkOutlineActor {
            kind,
            device_id: self.core.device_id.clone(),
            chat_id: chat_id.map(str::to_owned),
            message_id: None,
        }
    }

    fn write(
        &self,
        actor: &WorkOutlineActor,
        mutation: WorkOutlineMutation,
    ) -> Result<mast_proto::WorkOutlineMutateReply, String> {
        self.core
            .workspace
            .work_outline_mutate(&mutation, actor, &[])
            .map_err(|error| format!("{}: {error}", mutation.op_name()))
    }

    fn operation_id(name: &str) -> String {
        format!("handoff-directives-{name}")
    }

    /// Propose a directive and return its id.
    fn propose(&self, actor: &WorkOutlineActor, row: Proposal<'_>) -> Result<String, String> {
        let scope = match row.project {
            Some(project) => DirectiveScope::work_item(project),
            None => DirectiveScope::space_root(),
        };
        let reply = self.write(
            actor,
            WorkOutlineMutation::ProposeDirective(Box::new(ProposeDirectiveParams {
                space_id: Some(self.space_id.to_owned()),
                scope,
                kind: row.kind,
                topic: row.topic.to_owned(),
                text: row.text.to_owned(),
                source: row.source,
                supersedes: row.supersedes,
                expires_when: None,
                rationale: None,
                operation_id: Self::operation_id(row.name),
            })),
        )?;
        reply
            .directive_id
            .ok_or_else(|| format!("proposing {} returned no directive id", row.name))
    }

    /// A `userMessage` source for a message the user typed in `chat_id`, built from the stored
    /// transcript the way the engine's `directive_propose` verifies one.
    fn cited_message(&self, chat_id: &str, message_id: &str) -> Result<DirectiveSource, String> {
        let handle = self.core.doc_host.open(chat_id).map_err(|e| e.to_string())?;
        let entries = handle.doc().read_entries().map_err(|e| e.to_string())?;
        let entry = entries
            .iter()
            .find(|entry| entry.id == message_id)
            .ok_or_else(|| format!("seeded message {message_id} is not in chat {chat_id}"))?;
        if !matches!(entry.role, mast_doc::MessageRole::User) {
            return Err(format!("seeded message {message_id} is not a user message"));
        }
        let text = entry
            .parts
            .iter()
            .filter_map(|part| match part {
                mast_doc::MessagePart::Text { text, .. } => Some(text.as_str()),
                _ => None,
            })
            .collect::<Vec<_>>()
            .join("\n\n");
        let text = text.trim();
        Ok(DirectiveSource::UserMessage {
            chat_id: chat_id.to_owned(),
            message_id: message_id.to_owned(),
            excerpt: text.chars().take(limits::MAX_EXCERPT_CHARS).collect(),
            content_hash: text_hash(text),
        })
    }

    /// The user approves `project`'s current directive set as a recorded revision.
    fn record_approved_revision(&self, name: &str, project: &str) -> Result<(), String> {
        let user = self.actor(WorkOutlineActorKind::User, None);
        self.write(
            &user,
            WorkOutlineMutation::RecordDirectiveSetRevision(Box::new(RecordDirectiveSetRevisionParams {
                space_id: self.space_id.to_owned(),
                project_item_id: Some(project.to_owned()),
                holder_chat_id: None,
                approved: true,
                operation_id: Self::operation_id(name),
            })),
        )
        .map(|_| ())
    }

    /// One card pass, then a read of the outline to confirm `project` has an open card. The
    /// engine's own card loop also runs under `ui-driver-hooks` and may create the card first, so
    /// the pass's `created` count proves nothing; the outline does. The caller proposes the next
    /// project's rows only after this returns, so the cards are created in project order whichever
    /// of the pass and the loop writes them.
    fn raise_card(&self, project: &str) -> Result<(), String> {
        let now_ms = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_err(|e| e.to_string())
            .and_then(|elapsed| i64::try_from(elapsed.as_millis()).map_err(|e| e.to_string()))?;
        let report = mast_engine::directives::card::reconcile_card_space(
            &self.core.workspace,
            self.space_id,
            now_ms,
        );
        if report.failed != 0 {
            return Err(format!("the directive card pass failed a write: {report:?}"));
        }
        let inputs = self.core.workspace.work_outline_inputs(self.space_id);
        let snapshot = mast_doc::materialize_work_outline(self.space_id, &inputs);
        let key = format!("{DIRECTIVE_CARD_KEY_PREFIX}{project}");
        let raised = snapshot
            .user_action_requests
            .iter()
            .any(|request| request.is_unresolved() && request.dedupe_key.as_deref() == Some(key.as_str()));
        if !raised {
            return Err(format!("expected an open directive card for project {project}, the pass did {report:?}"));
        }
        Ok(())
    }
}

/// The `handoff-directives` preset: two projects whose directive sets await review.
///
/// Both projects first hold approved directives (written by the user) that the user approves as a
/// recorded revision, so the diff has a base. Then the changes that await review arrive: agent
/// proposals (proposed), agent rows citing a real message in the chat's transcript (provisional),
/// one of which replaces an approved directive that has copies, an edited directive, an expired
/// one, and an `import` row from the system. Project A (item 3) holds the card flow and project B
/// (item 8, with its own chat) the hand-off dialog flow, so accepting A's rows cannot empty B's
/// diff. A Space-root directive completes the sets. Labels follow the order written here:
/// D-1 Space root; A base D-2 to D-7 (D-3 is edited, D-5 is replaced by D-11, D-6 expires); B base
/// D-8, D-9; A pending D-10 (provisional), D-11 (provisional, replaces D-5), D-12 and D-13
/// (proposed); B pending D-14 (provisional), D-15 (proposed), D-16 (import, proposed).
///
/// The first card is raised before B's rows exist, so A's card is older and sorts first in Needs You.
async fn seed_directives(
    core: &EngineCore,
    client: &mast_rpc::RpcClient,
    world: &SmallWorld,
) -> Result<(), String> {
    let project_a = &world.items[SmallWorld::HANDOFF_DIRECTIVES_PROJECT_A];
    let project_b = &world.items[SmallWorld::HANDOFF_DIRECTIVES_PROJECT_B];
    let chat_a = world.chats[SmallWorld::HANDOFF_DIRECTIVES_CHAT_A].id.as_str();
    let chat_b = world.chats[SmallWorld::HANDOFF_DIRECTIVES_CHAT_B].id.as_str();
    for project in [project_a, project_b] {
        let mark_project =
            WorkOutlineMutation::UpdateWorkItem(mast_proto::UpdateWorkItemParams {
                work_item_id: project.id.clone(),
                changes: mast_proto::WorkItemChanges { is_project: Some(true), ..Default::default() },
                operation_id: format!("{}-project", project.operation_id),
            });
        outline(client, serde_json::to_value(mark_project).map_err(|e| e.to_string())?).await?;
    }
    let seed = DirectiveSeed { core, space_id: &project_a.space_id };
    let user = seed.actor(WorkOutlineActorKind::User, None);
    let system = seed.actor(WorkOutlineActorKind::System, None);
    let agent_a = seed.actor(WorkOutlineActorKind::Agent, Some(chat_a));
    let agent_b = seed.actor(WorkOutlineActorKind::Agent, Some(chat_b));
    let (a, b) = (project_a.id.as_str(), project_b.id.as_str());

    // Approved by the user: the sets the last hand-off was told about.
    seed.propose(&user, Proposal::rule("space-pr", None, "git.main", "Never push to main without a pull request."))?;
    seed.propose(&user, Proposal::rule("a-focus", Some(a), "testing.focus", "Run the focused test target before pushing."))?;
    let slots = seed.propose(&user, Proposal::rule("a-slots", Some(a), "cargo.slots", "Use the desktop slots a to f for builds."))?;
    seed.propose(&user, Proposal::rule("a-notes", Some(a), "release.notes", "Keep release notes in the changelog fragments."))?;
    let store = seed.propose(&user, Proposal::rule("a-store", Some(a), "testing.store", "Prefer the sqlite fixture store in tests."))?;
    let hold = seed.propose(
        &user,
        Proposal {
            kind: DirectiveKind::Decision,
            ..Proposal::rule("a-hold", Some(a), "merge.hold", "Hold merges until the search ticket completes.")
        },
    )?;
    seed.propose(
        &user,
        Proposal {
            kind: DirectiveKind::Preference,
            ..Proposal::rule("a-branches", Some(a), "git.branches", "Name feature branches after the Linear ticket.")
        },
    )?;
    seed.propose(&user, Proposal::rule("b-repro", Some(b), "crash.repro", "Reproduce a crash with a failing test first."))?;
    seed.propose(&user, Proposal::rule("b-path", Some(b), "crash.reports", "Attach the worktree path to every crash report."))?;
    seed.record_approved_revision("a-base", a)?;
    seed.record_approved_revision("b-base", b)?;

    // What changed in project A since: an edit, an expiry, and the rows awaiting review.
    let edit = DirectiveDecision {
        directive_id: slots,
        action: DirectiveDecisionAction::Edit,
        text: Some("Use the desktop slots a to f for builds, and slots g and h as overflow.".into()),
        supersedes: None,
        reason: None,
    };
    seed.write(
        &user,
        WorkOutlineMutation::ReviewDirectives(Box::new(ReviewDirectivesParams {
            space_id: seed.space_id.to_owned(),
            project_item_id: Some(a.to_owned()),
            review_id: None,
            decisions: vec![edit],
            accept_all: None,
            operation_id: DirectiveSeed::operation_id("a-slots-edit"),
        })),
    )?;
    seed.write(
        &system,
        WorkOutlineMutation::ExpireDirective(Box::new(ExpireDirectiveParams {
            directive_id: hold,
            reason: "The search ticket completed".into(),
            operation_id: DirectiveSeed::operation_id("a-hold-expire"),
        })),
    )?;
    let slots_message = seed.cited_message(chat_a, crate::world::HANDOFF_DIRECTIVES_SLOTS_MESSAGE.0)?;
    let store_message = seed.cited_message(chat_a, crate::world::HANDOFF_DIRECTIVES_STORE_MESSAGE.0)?;
    seed.propose(
        &agent_a,
        Proposal {
            kind: DirectiveKind::Preference,
            source: Some(slots_message),
            ..Proposal::rule("a-laptop", Some(a), "cargo.slots", "Build on the laptop only when the desktop slots are full.")
        },
    )?;
    seed.propose(
        &agent_a,
        Proposal {
            source: Some(store_message),
            supersedes: vec![store.clone()],
            ..Proposal::rule("a-memory-store", Some(a), "testing.store", "Use the in-memory store in tests; the sqlite fixture store is retired.")
        },
    )?;
    seed.propose(&agent_a, Proposal::rule("a-clippy", Some(a), "lint.clippy", "Run clippy on every push."))?;
    seed.propose(&agent_a, Proposal::rule("a-squash", Some(a), "git.history", "Squash fixup commits before asking for review."))?;
    for (name, kind, locator) in [
        ("a-store-doc", DirectiveCopyKind::RepoDoc, "docs/testing.md"),
        ("a-store-memory", DirectiveCopyKind::ClaudeMemory, "memory/feedback_testing.md"),
    ] {
        seed.write(
            &agent_a,
            WorkOutlineMutation::RecordDirectiveCopy(Box::new(RecordDirectiveCopyParams {
                directive_id: store.clone(),
                kind,
                locator: locator.to_owned(),
                device_id: None,
                hash: None,
                operation_id: DirectiveSeed::operation_id(name),
            })),
        )?;
    }
    seed.raise_card(a)?;

    // Project B's card is raised after A's, so it is the younger request.
    std::thread::sleep(std::time::Duration::from_millis(5));
    let crash_message = seed.cited_message(chat_b, crate::world::HANDOFF_DIRECTIVES_CRASH_MESSAGE.0)?;
    seed.propose(
        &agent_b,
        Proposal {
            source: Some(crash_message),
            ..Proposal::rule("b-clean", Some(b), "crash.repro", "Reproduce a crash on a clean worktree before filing it.")
        },
    )?;
    seed.propose(&agent_b, Proposal::rule("b-link", Some(b), "crash.reports", "Link the failing test in the crash report."))?;
    seed.propose(
        &system,
        Proposal {
            source: Some(DirectiveSource::Import { locator: "CLAUDE.md".into() }),
            ..Proposal::rule("b-import", Some(b), "worktrees", "Ask before deleting a worktree.")
        },
    )?;
    seed.raise_card(b)
}

/// Create spaces, chats, transcripts and the outline in the engine store under
/// `scratch.data()`. The caller owns the engine and the final flush.
pub(crate) async fn materialize_engine(
    scratch: &ScratchDirectories,
    world: &SmallWorld,
    core: &EngineCore,
) -> Result<(), String> {
    for (index, space) in world.spaces.iter().enumerate() {
        let mut repo = scratch.repositories().join(&space.repository);
        if world.shape.is_some() {
            repo = repo.join("spaces").join(index.to_string());
            std::fs::create_dir_all(&repo).map_err(|e| e.to_string())?;
        }
        core.workspace
            .create_space(
                &space.id,
                &core.device_id,
                &repo.to_string_lossy(),
                Some(space.name.clone()),
                true,
            )
            .map_err(|e| e.to_string())?;
    }
    for (index, chat) in world.chats.iter().enumerate() {
        let cwd = worktree_path(scratch, &chat.worktree);
        // `roles-details-tab`: the Lead started chat 3 (its Reviewer, which shows "Reports to") and
        // chat 2 (its Verifier); `seed_details_tab_tree` records their launch roles.
        let under_lead = [SmallWorld::ROLES_DETAILS_TAB_REPORT, SmallWorld::ROLES_DETAILS_TAB_VERIFIER];
        let parent = (world.preset == SmallWorld::ROLES_DETAILS_TAB && under_lead.contains(&index))
            .then(|| world.chats[SmallWorld::ROLES_DETAILS_TAB_CHAT].id.clone());
        core.workspace
            .create_chat_with_parent(
                &chat.id,
                Some(&chat.space_id),
                None,
                None,
                Some(cwd.to_string_lossy().into_owned()),
                parent,
            )
            .map_err(|e| e.to_string())?;
        core.workspace
            .rename_chat(&chat.id, &chat.title)
            .map_err(|e| e.to_string())?;
        if chat.archived {
            core.workspace
                .set_chat_archived(&chat.id, true)
                .map_err(|e| e.to_string())?;
        }
        let handle = core.doc_host.open(&chat.id).map_err(|e| e.to_string())?;
        for entry in &chat.entries {
            let entry: mast_doc::SessionMessageEntry =
                serde_json::from_value(entry.clone()).map_err(|e| e.to_string())?;
            handle
                .doc()
                .push_message(&entry)
                .map_err(|e| e.to_string())?;
        }
    }
    if world.preset == SmallWorld::COMPOSER_QUEUE {
        use mast_doc::{QueueDeliveryGate, QueuedMessage};

        let handle = core.doc_host.open(&world.chats[0].id).map_err(|e| e.to_string())?;
        let device = core.device_id.as_str();
        let mut review = QueuedMessage::new(
            "fixture-review", "[Mast system message] Recover worker update", device,
        );
        review.delivery_gate = Some(QueueDeliveryGate::ReviewRequired {
            previous_lease_id: "fixture-expired-edit".into(),
            owner_device_id: device.into(),
            since_ms: world.clock_ms,
            base_text_hash: "fixture-review-hash".into(),
        });
        let mut relay = QueuedMessage::new(
            "fixture-relay", "[Message from Mast chat] Relay the status digest", device,
        );
        relay.source_chat_id = Some(world.chats[1].id.clone());
        let reply = QueuedMessage::new(
            "fixture-reply", "Re: \"Review the workspace\": Approved", device,
        );
        // The review gate deliberately heads the queue so the fixture survives boot.
        for row in [review, relay, reply] {
            handle.doc().push_queued(&row).map_err(|e| e.to_string())?;
        }
    }
    let client = mast_rpc::memory_client(core.rpc_service());
    for item in &world.items {
        let mut params = json!({
            "op": "createWorkItem", "spaceId": item.space_id, "title": item.title,
            "status": item.status, "operationId": item.operation_id,
        });
        if let Some(parent) = item.parent {
            params["parentWorkItemId"] = json!(world.items[parent].id);
        }
        outline(&client, params).await?;
    }
    if world.preset == SmallWorld::ITEM_MODEL_DEFAULTS || world.preset == SmallWorld::MODEL_SUGGESTIONS {
        seed_model_defaults(&client, world).await?;
    }
    if world.preset == SmallWorld::LIVING_DOCS {
        let project = &world.items[SmallWorld::LIVING_DOCS_PROJECT];
        let mark_project = mast_proto::WorkOutlineMutation::UpdateWorkItem(mast_proto::UpdateWorkItemParams {
            work_item_id: project.id.clone(),
            changes: mast_proto::WorkItemChanges { is_project: Some(true), ..Default::default() },
            operation_id: format!("{}-project", project.operation_id),
        });
        outline(&client, serde_json::to_value(mark_project).map_err(|e| e.to_string())?).await?;
    }
    if world.preset == SmallWorld::MODEL_SUGGESTIONS {
        seed_model_fit_ledger(&EngineProfile::local_store_root(scratch.data()), world)?;
    }
    if let Some(shape) = &world.shape {
        if shape.chat_pr_links > 0 && world.chats.is_empty() {
            return Err("PR links need chats".into());
        }
        for index in 0..shape.chat_pr_links {
            core.workspace
                .add_chat_pr_link(
                    &world.chats[index % world.chats.len()].id,
                    &format!("https://github.com/fixture/repository/pull/{}", index + 1),
                    mast_proto::ChatLinkSource::Manual,
                )
                .map_err(|e| e.to_string())?;
        }
        if shape.item_pr_refs > 0 && world.items.is_empty() {
            return Err("PR references need items".into());
        }
        for index in 0..shape.item_pr_refs {
            outline(&client, json!({"op": "createWorkItemExternalReference",
                "workItemId": world.items[index % world.items.len()].id, "provider": "github",
                "referenceType": "pullRequest", "externalId": format!("fixture/repository#{}", index + 1),
                "url": format!("https://github.com/fixture/repository/pull/{}", index + 1),
                "operationId": format!("fixture-ref-{index}")})).await?;
        }
    }
    for (index, (chat, item)) in (if world.shape.is_none() {
        vec![(0usize, 3usize), (1, 4), (2, 8)]
    } else {
        vec![]
    })
    .into_iter()
    .enumerate()
    {
        outline(
            &client,
            json!({"op": "assignChatToWorkItem", "chatId": world.chats[chat].id,
                   "workItemId": world.items[item].id,
                   "operationId": format!("{}-assign-{index}", world.items[0].operation_id)}),
        )
        .await?;
    }
    if world.shape.is_some() {
        let mut items_by_space: std::collections::HashMap<&str, Vec<_>> =
            std::collections::HashMap::new();
        for item in &world.items {
            items_by_space.entry(&item.space_id).or_default().push(item);
        }
        let mut positions = std::collections::HashMap::new();
        for (index, chat) in world.chats.iter().enumerate() {
            let Some(items) = items_by_space.get(chat.space_id.as_str()) else {
                continue;
            };
            let position = positions.entry(&chat.space_id).or_insert(0usize);
            let item = items[*position % items.len()];
            *position += 1;
            outline(
                &client,
                json!({"op": "assignChatToWorkItem", "chatId": chat.id,
                "workItemId": item.id, "operationId": format!("fixture-assign-{index}")}),
            )
            .await?;
        }
    }
    for (index, request) in world.requests.iter().enumerate() {
        let operation = if world.shape.is_some() {
            format!("fixture-{:016x}-request-{index}", world.seed)
        } else {
            format!("{}-request-{index}", world.items[0].operation_id)
        };
        let created = outline(
            &client,
            json!({"op": "createUserActionRequest", "workItemId": world.items[request.item].id,
                   "origin": {"kind": "chat", "chatId": world.chats[request.chat].id},
                   "text": request.text, "info": request.detail,
                   "dedupeKey": operation, "operationId": operation}),
        )
        .await?;
        if request.answered {
            outline(
                &client,
                json!({"op": "resolveUserActionRequest",
                       "userActionRequestId": created["userActionRequestId"],
                       "note": "Use a new worktree.", "operationId": format!("{operation}-resolve")}),
            )
            .await?;
        }
    }
    // After the assignments: an agent's Ask needs its Chat on the item.
    if world.preset == SmallWorld::NEEDS_YOU_ASK {
        seed_needs_you_ask(&core.workspace, world)?;
    }
    if let Some(shape) = &world.shape {
        for index in 0..shape.friction_reports {
            let space = &world.spaces[index % world.spaces.len()];
            let report = serde_json::from_value(json!({
                "id": format!("friction-{index}"), "kind": "bug", "summary": format!("Fixture report {index}"),
                "whatHappened": "A synthetic issue occurred.", "workaround": null,
                "suggestion": null, "approval": null, "severity": null,
                "provenance": {"chatId": "fixture-chat", "harness": "mock", "model": null,
                    "spaceId": space.id, "workItemId": null, "branch": null,
                    "createdAt": world.clock_ms, "source": "agent"},
                "fingerprint": format!("fixture-friction-{index}"), "occurrences": 1,
                "lastSeen": world.clock_ms, "status": "open"
            })).map_err(|e| format!("invalid fixture friction: {e}"))?;
            core.workspace
                .record_friction(report)
                .map_err(|e| e.to_string())?;
        }
    }
    if world.preset == SmallWorld::HANDOFF_DIRECTIVES {
        seed_directives(core, &client, world).await?;
    }
    if world.preset == SmallWorld::ROLES_DETAILS_TAB {
        let item = &world.items[SmallWorld::ROLES_DETAILS_TAB_ITEM];
        let chat = &world.chats[SmallWorld::ROLES_DETAILS_TAB_CHAT];
        core.workspace
            .adopt_standing_role(mast_proto::StandingRoleKind::Lead, &item.id, &chat.id, &[])
            .map_err(|error| format!("adopting the Lead role: {error}"))?;
        seed_details_tab_tree(core, &client, world).await?;
    }
    if world.preset == SmallWorld::ROLES_ROWS
        || world.preset == SmallWorld::SPACE_MANAGER
        || world.preset == SmallWorld::SPACE_MANAGER_START
        || world.preset == SmallWorld::ROLES_OUTLINE_C
    {
        seed_role_rows(core, &client, world).await?;
    }
    if world.preset == SmallWorld::SPACE_MANAGER {
        seed_space_manager(scratch, core, &client, world).await?;
    }
    if world.preset == SmallWorld::SPACE_MANAGER_START {
        mark_bugs_a_project(&client, world).await?;
    }
    if world.preset == SmallWorld::ROLES_OUTLINE_C {
        seed_outline_c(core, &client, world).await?;
    }
    if world.preset == SmallWorld::REPARENT {
        seed_reparent(core, &client, world).await?;
    }
    if world.preset == SmallWorld::SWARM_MATRIX {
        seed_swarm_matrix(scratch, core, &client, world).await?;
    }
    materialize_feature_data(scratch, world, core, &client).await
}

/// The rest of the `roles-details-tab` role tree: a Manager over the Lead's project, a
/// Coordinator under the Lead's item, and the Lead's Reviewer and Verifier chats, so the Details
/// tab draws three levels with every role kind.
async fn seed_details_tab_tree(core: &EngineCore, client: &mast_rpc::RpcClient, world: &SmallWorld) -> Result<(), String> {
    let (manager_item, manager_chat) = SmallWorld::ROLES_DETAILS_TAB_MANAGER;
    let project = &world.items[manager_item];
    let mark_project = mast_proto::WorkOutlineMutation::UpdateWorkItem(mast_proto::UpdateWorkItemParams {
        work_item_id: project.id.clone(),
        changes: mast_proto::WorkItemChanges { is_project: Some(true), ..Default::default() },
        operation_id: format!("{}-details-tab-project", project.operation_id),
    });
    outline(client, serde_json::to_value(mark_project).map_err(|e| e.to_string())?).await?;
    let (coordinator_item, coordinator_chat) = SmallWorld::ROLES_DETAILS_TAB_COORDINATOR;
    for (role, item, chat) in [
        (mast_proto::StandingRoleKind::Manager, manager_item, manager_chat),
        (mast_proto::StandingRoleKind::Coordinator, coordinator_item, coordinator_chat),
    ] {
        core.workspace
            .adopt_standing_role(role, &world.items[item].id, &world.chats[chat].id, &[])
            .map_err(|error| format!("adopting the {role:?} role: {error}"))?;
    }
    for (chat, role) in [
        (SmallWorld::ROLES_DETAILS_TAB_REPORT, mast_proto::LaunchRole::Reviewer),
        (SmallWorld::ROLES_DETAILS_TAB_VERIFIER, mast_proto::LaunchRole::Verifier),
    ] {
        seed_launch_role(core, &world.chats[chat].id, role)?;
    }
    Ok(())
}

/// The `roles-rows` preset: the project goes through the same mutation the UI sends, then each
/// chat adopts its role through the engine, as a role's first start does.
async fn seed_role_rows(core: &EngineCore, client: &mast_rpc::RpcClient, world: &SmallWorld) -> Result<(), String> {
    let project = &world.items[SmallWorld::ROLES_ROWS_PROJECT];
    let mark_project = mast_proto::WorkOutlineMutation::UpdateWorkItem(mast_proto::UpdateWorkItemParams {
        work_item_id: project.id.clone(),
        changes: mast_proto::WorkItemChanges { is_project: Some(true), ..Default::default() },
        operation_id: format!("{}-roles-project", project.operation_id),
    });
    outline(client, serde_json::to_value(mark_project).map_err(|e| e.to_string())?).await?;
    for (index, (role, item, chat)) in SmallWorld::ROLES_ROWS_ROLES.into_iter().enumerate() {
        // Each role chat belongs to the item it holds the role on.
        outline(
            client,
            json!({"op": "assignChatToWorkItem", "chatId": world.chats[chat].id,
                   "workItemId": world.items[item].id,
                   "operationId": format!("{}-roles-assign-{index}", world.items[0].operation_id)}),
        )
        .await?;
        core.workspace
            .adopt_standing_role(role, &world.items[item].id, &world.chats[chat].id, &[])
            .map_err(|error| format!("adopting the {role:?} role: {error}"))?;
    }
    Ok(())
}

/// The Space status the `space-manager` preset publishes, with `{features}`, `{bugs}` and
/// `{manager}` replaced by item and chat ids, and `{now}` by the wall clock.
pub const SPACE_MANAGER_STATUS: &str = r#"{
  "updatedAtMs": {now},
  "summary": "Features is moving; Bugs is blocked on a crash repro. Two things need you.",
  "asks": [
    {"topic": "release", "title": "Approve the search release", "detail": "Every Features item has landed and been reviewed.",
     "project": "{features}", "actions": ["Approve", "Hold"], "dedupeKey": "release-search"},
    {"topic": "triage", "title": "Pick an owner for the worktree crash", "detail": "No one has taken it for three days.",
     "project": "{bugs}", "actions": ["Open"], "dedupeKey": "owner-worktree-crash"}
  ],
  "projects": [
    {"itemId": "{features}", "name": "Features", "coordination": "manager", "roleChat": "{manager}", "state": "building",
     "lastDigest": {"atMs": {now}, "text": "Search lands today; Dark theme polish is next."},
     "openActions": 1, "done": 1, "total": 5},
    {"itemId": "{bugs}", "name": "Bugs", "coordination": "off", "state": "blocked",
     "blockers": ["Waiting on a crash repro"], "staleSinceMs": {stale}, "done": 1, "total": 5}
  ]
}"#;

/// Make "Bugs" (item 2) a project, so the Space Manager watches two.
async fn mark_bugs_a_project(client: &mast_rpc::RpcClient, world: &SmallWorld) -> Result<(), String> {
    let bugs = &world.items[2];
    let mark_bugs = WorkOutlineMutation::UpdateWorkItem(mast_proto::UpdateWorkItemParams {
        work_item_id: bugs.id.clone(),
        changes: mast_proto::WorkItemChanges { is_project: Some(true), ..Default::default() },
        operation_id: format!("{}-sm-project", bugs.operation_id),
    });
    outline(client, serde_json::to_value(mark_bugs).map_err(|e| e.to_string())?).await?;
    Ok(())
}

/// Turn the Space Manager on, give it chat [`SmallWorld::SPACE_MANAGER_CHAT`] and publish its Space
/// status, as its first start and first report do.
async fn seed_space_manager(
    scratch: &ScratchDirectories,
    core: &EngineCore,
    client: &mast_rpc::RpcClient,
    world: &SmallWorld,
) -> Result<(), String> {
    let space = &world.spaces[0];
    let chat = &world.chats[SmallWorld::SPACE_MANAGER_CHAT];
    let bugs = &world.items[2];
    mark_bugs_a_project(client, world).await?;
    core.workspace.set_space_manager_enabled(&space.id, true, "fixture-space-manager-on")?;
    core.workspace
        .adopt_standing_role(mast_proto::StandingRoleKind::SpaceManager, &space.id, &chat.id, &[])
        .map_err(|error| format!("adopting the Space Manager role: {error}"))?;
    // The briefing reads "Updated … ago" against the wall clock, so the status is stamped now
    // rather than at the fixed world clock (which would read as months old).
    let now_ms = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|elapsed| elapsed.as_millis() as i64)
        .unwrap_or(world.clock_ms);
    let body = SPACE_MANAGER_STATUS
        .replace("{features}", &world.items[SmallWorld::ROLES_ROWS_PROJECT].id)
        .replace("{bugs}", &bugs.id)
        .replace("{manager}", &world.chats[0].id)
        .replace("{stale}", &(now_ms - 3 * 24 * 60 * 60 * 1000).to_string())
        .replace("{now}", &now_ms.to_string());
    mast_proto::validate_space_status(&body)?;
    let path = main_repo(scratch, world).join("fixture-space-status.md");
    std::fs::write(&path, body).map_err(|e| e.to_string())?;
    core.artifacts
        .register(&ArtifactRegisterParams {
            space_id: space.id.clone(),
            chat_id: Some(chat.id.clone()),
            path: path.to_string_lossy().into_owned(),
            title: Some(mast_proto::SPACE_STATUS_TITLE.into()),
            kind: Some(mast_proto::ArtifactKind::Markdown),
            role: Some(mast_proto::SPACE_STATUS_ROLE.into()),
            ..Default::default()
        })
        .map_err(|e| e.to_string())?;
    Ok(())
}

/// The `roles-outline-c` preset's Chats: each joins its item, then records its launch role.
async fn seed_outline_c(core: &EngineCore, client: &mast_rpc::RpcClient, world: &SmallWorld) -> Result<(), String> {
    for (index, (chat, item, role)) in SmallWorld::ROLES_OUTLINE_C_CHATS.into_iter().enumerate() {
        outline(
            client,
            json!({"op": "assignChatToWorkItem", "chatId": world.chats[chat].id,
                   "workItemId": world.items[item].id,
                   "operationId": format!("{}-outline-c-assign-{index}", world.items[0].operation_id)}),
        )
        .await?;
        seed_launch_role(core, &world.chats[chat].id, role)?;
    }
    Ok(())
}

/// Record `role` as the launch role of a materialized chat row (its registry `launchRole`), as
/// the engine does when it starts a chat in a role. Shared by the presets that need role rows.
pub(crate) fn seed_launch_role(
    core: &EngineCore,
    chat_id: &str,
    role: mast_proto::LaunchRole,
) -> Result<(), String> {
    core.workspace
        .set_chat_launch_role_if_absent(chat_id, role)
        .map_err(|error| format!("recording the {role:?} launch role on {chat_id}: {error}"))?;
    Ok(())
}

/// A Manager over project item 3, a Lead over item 4, a worker parented to the Manager and a chat on
/// another device parented to the Lead.
async fn seed_reparent(
    core: &EngineCore,
    client: &mast_rpc::RpcClient,
    world: &SmallWorld,
) -> Result<(), String> {
    let project = &world.items[SmallWorld::REPARENT_PROJECT];
    let lead_item = &world.items[SmallWorld::REPARENT_LEAD_ITEM];
    let chat = |index: usize| world.chats[index].id.as_str();
    let mark_project = WorkOutlineMutation::UpdateWorkItem(mast_proto::UpdateWorkItemParams {
        work_item_id: project.id.clone(),
        changes: mast_proto::WorkItemChanges { is_project: Some(true), ..Default::default() },
        operation_id: format!("{}-project", project.operation_id),
    });
    outline(client, serde_json::to_value(mark_project).map_err(|e| e.to_string())?).await?;
    core.workspace
        .adopt_standing_role(mast_proto::StandingRoleKind::Manager, &project.id, chat(SmallWorld::REPARENT_MANAGER_CHAT), &[])?;
    core.workspace
        .adopt_standing_role(mast_proto::StandingRoleKind::Lead, &lead_item.id, chat(SmallWorld::REPARENT_LEAD_CHAT), &[])?;
    core.workspace
        .set_chat_parent(chat(SmallWorld::REPARENT_WORKER_CHAT), Some(chat(SmallWorld::REPARENT_MANAGER_CHAT)), "fixture", world.clock_ms)?;
    // The row as another device's sync would deliver it: hosted elsewhere.
    let remote = core.workspace.chat(chat(SmallWorld::REPARENT_REMOTE_CHAT)).map_err(|e| e.to_string())?
        .ok_or("the remote chat row is missing")?;
    core.workspace
        .import_chat_row(&mast_proto::Chat { device_id: "other-device".into(), ..remote })
        .map_err(|e| e.to_string())?;
    core.workspace
        .set_chat_parent(chat(SmallWorld::REPARENT_REMOTE_CHAT), Some(chat(SmallWorld::REPARENT_LEAD_CHAT)), "fixture", world.clock_ms)?;
    Ok(())
}

/// The `swarm-matrix` plan: the artifact kit's example plan with a requirements matrix. A valid plan
/// maps every REQ to a ticket, a command and a doc, so the states come from the plan's tickets and the
/// Living Docs: REQ-1 is traced, REQ-2 waits on question Q-1 (ticket T4), REQ-3's doc has drifted (a
/// gap) and REQ-4's doc owes an update.
fn swarm_matrix_plan() -> Result<String, String> {
    let mut plan: Value = serde_json::from_str(include_str!("../../../docs/artifact-kit/plan-example.json"))
        .map_err(|e| e.to_string())?;
    for ticket in plan["tickets"].as_array_mut().ok_or("the example plan has no tickets")? {
        ticket["contextPacket"] = json!({"tier": 2, "estimatedTokens": 4000});
    }
    let req = |id: &str, text: &str, ticket: &str, command: &str, doc: &str| {
        json!({"id": id, "text": text, "tickets": [ticket], "acceptanceCommands": [command], "docRequirements": [doc]})
    };
    plan["requirements"] = json!([
        req("REQ-1", "Order history lists past orders", "T1", "cargo nextest run -p orders history", "docs/orders.md"),
        req("REQ-2", "Order history filters by status", "T4", "cargo nextest run -p orders filters", "docs/orders.md"),
        req("REQ-3", "Order history exports to CSV", "T5", "cargo nextest run -p orders export", "docs/export.md"),
        req("REQ-4", "Order history loads under a second", "T7", "cargo nextest run -p orders load", "docs/api.md"),
    ]);
    Ok(plan.to_string())
}

/// Project item 3 with a Lead over item 4, a pinned plan with a requirements matrix, and the plan's
/// docs in the project's Living Docs ledger.
async fn seed_swarm_matrix(
    scratch: &ScratchDirectories,
    core: &EngineCore,
    client: &mast_rpc::RpcClient,
    world: &SmallWorld,
) -> Result<(), String> {
    let project = &world.items[SmallWorld::SWARM_MATRIX_PROJECT];
    let lead_item = &world.items[SmallWorld::SWARM_MATRIX_LEAD_ITEM];
    let mark_project = WorkOutlineMutation::UpdateWorkItem(mast_proto::UpdateWorkItemParams {
        work_item_id: project.id.clone(),
        changes: mast_proto::WorkItemChanges { is_project: Some(true), ..Default::default() },
        operation_id: format!("{}-project", project.operation_id),
    });
    outline(client, serde_json::to_value(mark_project).map_err(|e| e.to_string())?).await?;
    core.workspace.adopt_standing_role(
        mast_proto::StandingRoleKind::Lead,
        &lead_item.id,
        &world.chats[SmallWorld::SWARM_MATRIX_LEAD_CHAT].id,
        &[],
    )?;
    let path = main_repo(scratch, world).join("fixture-plan.json");
    std::fs::write(&path, swarm_matrix_plan()?).map_err(|e| e.to_string())?;
    let published = core.artifacts.register(&ArtifactRegisterParams {
        space_id: project.space_id.clone(),
        work_item_id: Some(project.id.clone()),
        path: path.to_string_lossy().into_owned(),
        title: Some("Order history plan".into()),
        kind: Some(mast_proto::ArtifactKind::Plan),
        ..Default::default()
    }).map_err(|e| e.to_string())?;
    core.artifacts.pin(&published.artifact_id, true).map_err(|e| e.to_string())?;
    seed_swarm_docs(core, &project.id)
}

/// The plan's docs in the project's Living Docs ledger: orders fresh, export drifted, api owed.
/// The ledger has no public write for a drift status, so this uses the engine's debug-build hook.
#[cfg(debug_assertions)]
fn seed_swarm_docs(core: &EngineCore, project_id: &str) -> Result<(), String> {
    use mast_proto::project_document_inventory::{DocDriftStatus, LivingDocRow};
    let store = core.sessions.agent_tokens().test_living_docs().ok_or("the engine has no Living Docs ledger")?;
    store.update(project_id, |ledger| {
        for (doc, status) in [
            ("repo:docs/orders.md", DocDriftStatus::Fresh),
            ("repo:docs/export.md", DocDriftStatus::DriftDetected),
            ("repo:docs/api.md", DocDriftStatus::OwedUpdate),
        ] {
            ledger.rows.push(LivingDocRow {
                doc_id: doc.into(),
                drift_status: status,
                owner_scope_item_id: project_id.into(),
                registered: true,
                ..LivingDocRow::default()
            });
        }
    })
}

#[cfg(not(debug_assertions))]
fn seed_swarm_docs(_: &EngineCore, _: &str) -> Result<(), String> {
    Err("the swarm-matrix preset seeds Living Docs through a debug-build hook; run a debug build".into())
}

async fn materialize_feature_data(
    scratch: &ScratchDirectories,
    world: &SmallWorld,
    core: &EngineCore,
    client: &mast_rpc::RpcClient,
) -> Result<(), String> {
    let space = &world.spaces[0];
    let repo = main_repo(scratch, world);
    let cwd = repo.to_string_lossy().into_owned();
    for task in &world.scheduled {
        let draft = ScheduledTaskDraft {
            name: task.title.into(),
            prompt: "Write a short report about the fixture project.".into(),
            cwd: cwd.clone(),
            space_id: Some(space.id.clone()),
            config: ChatConfig {
                harness: HarnessId::Mock,
                model: None,
                reasoning: None,
                model_options: Default::default(),
                sandbox: SandboxLevel::ReadOnly,
                auto_approve: false,
                approval_rules: false,
            },
            schedule: TaskSchedule::Cron {
                expression: "0 9 * * 1".into(),
                timezone: "UTC".into(),
            },
            enabled: false,
            grace_minutes: 0,
            cutover_confirmed: false,
            work_item_id: None,
            output: Default::default(),
            after_success: Default::default(),
            chat_mode: Default::default(),
            refresh: Default::default(),
            write_to_notion: Some(false),
        };
        let request = ScheduledTasksRequest::Save {
            id: task.id.clone(),
            expected_revision: 0,
            draft,
            operation_id: format!("{}-create", task.id),
        };
        client.call(mast_rpc::methods::SCHEDULED_TASKS, json!(request))
            .await.map_err(|e| e.to_string())?;
        let run_id = format!("{}-run", task.id);
        core.workspace.create_chat(&run_id, Some(&space.id), None, None, Some(cwd.clone()))
            .map_err(|e| e.to_string())?;
        core.workspace.rename_chat(&run_id, task.title).map_err(|e| e.to_string())?;
        core.workspace.set_chat_scheduled_task_info(&run_id, &ScheduledChat {
            task_id: task.id.clone(),
            task_name: task.title.into(),
            run_id: run_id.clone(),
            session_created_at: Some(world.clock_ms),
            ..Default::default()
        }).map_err(|e| e.to_string())?;
        if task.pinned {
            core.workspace.change_sidebar_pin(&SidebarPinChange::Section {
                change: SidebarSectionChange::PinScheduled {
                    task_id: task.id.clone(),
                    pinned: true,
                },
            }).map_err(|e| e.to_string())?;
        }
    }
    for (index, artifact) in world.artifacts.iter().enumerate() {
        let extension = if artifact.review_chat.is_some() { "json" } else { "md" };
        let path = repo.join(format!("fixture-artifact-{index}.{extension}"));
        std::fs::write(&path, artifact.body).map_err(|e| e.to_string())?;
        let (work_item_id, chat_id, kind) = match artifact.review_chat {
            Some(chat) => (
                None,
                Some(world.chats[chat].id.clone()),
                Some(mast_proto::ArtifactKind::Review),
            ),
            None => (Some(world.items[artifact.item].id.clone()), None, None),
        };
        core.artifacts.register(&ArtifactRegisterParams {
            space_id: space.id.clone(),
            work_item_id,
            chat_id,
            path: path.to_string_lossy().into_owned(),
            title: Some(artifact.title.into()),
            kind,
            ..Default::default()
        }).map_err(|e| e.to_string())?;
    }
    Ok(())
}

/// Build the whole world: repos first (chats point at worktrees), then stores.
pub async fn materialize(scratch: &ScratchDirectories, world: &SmallWorld) -> Result<(), String> {
    prepare_world(scratch, world)?;
    let core = open_core(scratch.data())?;
    let result = materialize_engine(scratch, world, &core).await;
    core.shutdown().await;
    result?;
    if world.preset == SmallWorld::LIVING_DOCS {
        seed_living_docs(scratch.data(), world)?;
    }
    Ok(())
}

/// The `living-docs` preset's ledger, written once the engine has stopped (it reads the file when it
/// starts): `docs/notes.md` owes an update because D-35 replaced a directive it still quotes, and
/// `README.md` is registered and fresh.
fn seed_living_docs(data: &Path, world: &SmallWorld) -> Result<(), String> {
    use mast_engine::living_docs::LivingDocStore;
    let project = &world.items[SmallWorld::LIVING_DOCS_PROJECT].id;
    let store = LivingDocStore::open(data)?;
    store.register(project, "repo:README.md", mast_proto::LivingDocClass::Spec, project, None, "")?;
    store.owe_update_at(
        project,
        "repo:docs/notes.md",
        project,
        "directive:D-35",
        "D-31 is replaced by D-35: builds run on the desktop only.",
        Some(12),
    )?;
    Ok(())
}

pub(crate) fn prepare_world(
    scratch: &ScratchDirectories,
    world: &SmallWorld,
) -> Result<(), String> {
    materialize_repos(scratch, world).map_err(|e| e.to_string())?;
    if let Some(shape) = &world.shape {
        std::fs::write(
            scratch.data().join("driver-pr-count"),
            shape.chat_pr_links.max(shape.item_pr_refs).to_string(),
        )
        .map_err(|e| e.to_string())?;
    }
    Ok(())
}

fn relative(root: &Path, path: &str) -> String {
    path.strip_prefix(root.to_str().unwrap_or_default())
        .unwrap_or(path)
        .to_owned()
}

/// Hash of the world's logical content: engine rows, transcripts, outline and
/// git refs/status. Paths are taken relative to the scratch root and wall-clock
/// stamps are excluded, so the same seed hashes the same in any scratch root.
pub fn snapshot_hash(
    scratch: &ScratchDirectories,
    world: &SmallWorld,
    core: &EngineCore,
) -> Result<String, String> {
    let lines = snapshot_lines(scratch, world, core)?;
    let mut hasher = Sha256::new();
    for line in &lines {
        hasher.update(line.as_bytes());
        hasher.update(*b"\n");
    }
    Ok(hasher
        .finalize()
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect())
}

/// The logical lines [`snapshot_hash`] hashes (also useful to diff two worlds).
pub fn snapshot_lines(
    scratch: &ScratchDirectories,
    world: &SmallWorld,
    core: &EngineCore,
) -> Result<Vec<String>, String> {
    let root = scratch.root();
    let mut lines: Vec<String> = Vec::new();
    for space in &world.spaces {
        let row = core
            .workspace
            .space(&space.id)
            .map_err(|e| e.to_string())?
            .ok_or("space missing")?;
        lines.push(format!(
            "space {} {:?} {}",
            space.id,
            row.name,
            relative(root, &row.path)
        ));
    }
    let mut chats = core.workspace.read_chats().map_err(|e| e.to_string())?;
    chats.sort_by(|a, b| a.id.cmp(&b.id));
    for chat in chats {
        lines.push(format!(
            "chat {} {:?} {} archived={}",
            chat.id,
            chat.title,
            relative(root, &chat.cwd.clone().unwrap_or_default()),
            chat.archived
        ));
        let handle = core.doc_host.open(&chat.id).map_err(|e| e.to_string())?;
        for entry in handle.doc().read_entries().map_err(|e| e.to_string())? {
            lines.push(format!(
                "entry {}",
                serde_json::to_string(&entry).map_err(|e| e.to_string())?
            ));
        }
        for link in core
            .workspace
            .chat_pr_links(&chat.id)
            .map_err(|e| e.to_string())?
        {
            lines.push(format!(
                "chat-pr {} {} {:?}",
                chat.id, link.url, link.source
            ));
        }
    }
    let service = mast_engine::work_outline::WorkOutlineService::new(core.workspace.clone());
    for space in &world.spaces {
        let snapshot = service.snapshot(&space.id);
        for item in &snapshot.items {
            lines.push(format!(
                "item {} parent={:?} {:?} {:?}/{:?}",
                item.id, item.parent_work_item_id, item.title, item.status, item.effective_status
            ));
        }
        for assignment in &snapshot.assignments {
            // Not the whole view: it carries the device id and a wall-clock stamp.
            lines.push(format!(
                "assignment {} {:?} {:?}",
                assignment.chat_id, assignment.work_item_id, assignment.state
            ));
        }
        let mut requests = snapshot.user_action_requests.clone();
        requests.sort_by(|a, b| a.id.cmp(&b.id));
        for request in requests {
            lines.push(format!(
                "request {} {:?} open={}",
                request.id,
                request.text,
                request.is_open()
            ));
        }
        for reference in &snapshot.external_references {
            lines.push(format!(
                "reference {} {} {}",
                reference.work_item_id, reference.reference_type, reference.url
            ));
        }
    }
    let mut repositories: Vec<_> = world.spaces.iter().map(|s| s.repository.as_str()).collect();
    repositories.extend(world.worktrees.iter().map(|w| w.repository.as_str()));
    repositories.sort_unstable();
    repositories.dedup();
    for repository in repositories {
        let repo = scratch.repositories().join(repository);
        for (cwd, args) in [
            (
                &repo,
                vec!["for-each-ref", "--format=%(refname) %(objectname)"],
            ),
            (&repo, vec!["worktree", "list", "--porcelain"]),
        ] {
            let out = git(scratch, cwd, &args, world.clock_ms).map_err(|e| e.to_string())?;
            lines.push(out.replace(root.to_str().unwrap_or_default(), "<root>"));
        }
    }
    for worktree in &world.worktrees {
        let path = worktree_path(scratch, &worktree.path);
        if path.is_dir() {
            lines.push(format!(
                "status {} {}",
                worktree.path,
                git(scratch, &path, &["status", "--porcelain"], world.clock_ms)
                    .map_err(|e| e.to_string())?
            ));
        } else {
            lines.push(format!("status {} deleted", worktree.path));
        }
    }
    Ok(lines)
}

/// Read the world back out of the stores as UI rows. Legacy interactive sessions can select the first chat.
pub fn load_rows(
    world: &SmallWorld,
    core: &EngineCore,
    select_first_chat: bool,
) -> Result<mast_ui::snapshot::WorldRows, String> {
    let mut spaces = Vec::new();
    for space in &world.spaces {
        spaces.push(
            core.workspace
                .space(&space.id)
                .map_err(|e| e.to_string())?
                .ok_or("space missing")?,
        );
    }
    let mut chats = core.workspace.read_chats().map_err(|e| e.to_string())?;
    // Deterministic order: the world's own chat order.
    chats.sort_by_key(|chat| world.chats.iter().position(|c| c.id == chat.id));
    let selected = if select_first_chat {
        world.chats.first().map(|chat| chat.id.clone())
    } else {
        None
    };
    let mut transcript = Vec::new();
    if let Some(id) = &selected {
        let handle = core.doc_host.open(id).map_err(|e| e.to_string())?;
        for entry in handle.doc().read_entries().map_err(|e| e.to_string())? {
            transcript.push(serde_json::to_value(entry).map_err(|e| e.to_string())?);
        }
    }
    let service = mast_engine::work_outline::WorkOutlineService::new(core.workspace.clone());
    Ok(mast_ui::snapshot::WorldRows {
        spaces,
        chats,
        outline: service.snapshot(&world.spaces[0].id),
        selected_chat: selected,
        transcript,
    })
}

#[cfg(test)]
mod tests {
    #[test]
    fn the_swarm_matrix_plan_validates_with_its_four_requirements() {
        let plan = mast_proto::plan::Plan::parse(&super::swarm_matrix_plan().unwrap()).unwrap();
        let reqs = plan.requirements.unwrap();
        assert_eq!(reqs.iter().map(|r| r.id.as_str()).collect::<Vec<_>>(), ["REQ-1", "REQ-2", "REQ-3", "REQ-4"]);
        let t4 = plan.tickets.unwrap().into_iter().find(|t| t.id == "T4").unwrap();
        assert_eq!(t4.status.questions, ["Q-1"], "REQ-2 is blocked on Q-1 through T4");
    }
}
