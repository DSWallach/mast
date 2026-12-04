//! Import Agents Files (T9) against a real `WorkspaceHost` and a fixture home:
//! one proposal per clause with its citation, nothing in force until the user
//! approves, and a re-run that proposes only what changed.

use std::sync::Arc;

use mast_proto::directives::{DirectiveDecision, DirectiveDecisionAction, ReviewDirectivesParams};
use mast_proto::{ApproveWorkItemInstructionProposalParams, RejectWorkItemInstructionProposalParams};

use super::*;
use crate::directives::memory;

const SPACE: &str = "sp-1";
const DEVICE: &str = "dev-a";

const USER_CLAUDE: &str = "\
# Working rules

- Never push to the fedora remote.
- Commits carry no agent attribution.

Builds run on the desktop,
behind the gate.
";
const REPO_CLAUDE: &str = "\
---
owner: team
---
# Repo

Build rules:
- Use nextest for tests.
- Run clippy with warnings denied.
  It is part of every review.

```sh
cargo clippy --workspace
```
<!-- not a clause -->
";
const RULE: &str = "Prefer short module names.\n";
const NOTE: &str = "---\nname: slots\nmetadata:\n  type: feedback\n---\n\nUse desktop slots a, b or c.\n";
const SKILL: &str = "---\nname: fmt\ndescription: Format the tree\n---\n\nRun the formatter.\n";
const SETTINGS: &str = r#"{
  "model": "x",
  "hooks": {
    "PreToolUse": [
      { "matcher": "Bash", "hooks": [ { "type": "command", "command": "echo pre", "timeout": 5 } ] }
    ]
  }
}
"#;

struct Rig {
    dir: tempfile::TempDir,
    host: WorkspaceHost,
    service: WorkOutlineService,
    import: AgentsImport,
    /// The run started on the fixture's clauses: its chat is the worker.
    run: StartedRun,
    worker: String,
}

fn now() -> i64 {
    chrono::Utc::now().timestamp_millis()
}

impl Rig {
    fn new() -> Self {
        let dir = tempfile::tempdir().unwrap();
        let host = WorkspaceHost::open(
            Arc::new(mast_sync::DocsStore::open(dir.path().join("store")).unwrap()),
            crate::workspace_host::WorkspaceHostConfig {
                device_id: DEVICE.into(),
                device_name: "Desktop".into(),
                platform: "linux".into(),
                org_id: "org".into(),
                user_id: "user".into(),
                edge: None,
            },
        )
        .unwrap();
        let home = dir.path().join("home");
        let project = dir.path().join("proj");
        write(&home.join(".claude/CLAUDE.md"), USER_CLAUDE);
        write(&home.join(".claude/skills/fmt/SKILL.md"), SKILL);
        write(&home.join(".claude/settings.json"), SETTINGS);
        write(&project.join("CLAUDE.md"), REPO_CLAUDE);
        write(&project.join(".claude/rules/naming.md"), RULE);
        let memory = home.join(".claude/projects").join(memory::project_key(&project)).join("memory");
        write(&memory.join("feedback_slots.md"), NOTE);
        write(&memory.join("MEMORY.md"), "- [Slots](feedback_slots.md)\n");
        host.create_space(SPACE, DEVICE, &project.to_string_lossy(), None, false).unwrap();
        let service = WorkOutlineService::new(host.clone());
        let import = AgentsImport::new(dir.path().join("data"), home);
        let fresh = import.prepare(&service, &host, now()).unwrap().fresh;
        let run = import.start_run(&service, DEVICE, SPACE, &fresh, &[], now(), |_, _| false).unwrap();
        let worker = run.chat_id.clone();
        // The RPC launches the worker's chat; here it is created directly.
        host.create_chat(&worker, Some(SPACE), Some(DEVICE), None, None).unwrap();
        Rig { dir, host, service, import, run, worker }
    }

    fn ledger_path(&self) -> PathBuf {
        self.dir.path().join("data").join(LEDGER_FILE)
    }

    fn items_titled_import(&self) -> Vec<mast_proto::WorkItemView> {
        self.service.snapshot(SPACE).items.into_iter().filter(|i| i.title == WORK_ITEM_TITLE).collect()
    }

    fn home(&self) -> PathBuf {
        self.dir.path().join("home")
    }

    fn prepare(&self) -> Prepared {
        self.import.prepare(&self.service, &self.host, now()).unwrap()
    }

    /// What the worker does: one `import_propose` per clause it was given.
    fn propose_all(&self, clauses: &[Clause]) -> Vec<ProposeOutcome> {
        clauses.iter().map(|c| self.propose(c).unwrap()).collect()
    }

    fn propose(&self, clause: &Clause) -> Result<ProposeOutcome, String> {
        self.import.propose(&self.service, &self.host, &self.worker, &args(clause), now())
    }

    fn list(&self) -> Vec<AgentsImportProposalView> {
        self.import.list(&self.service, &self.host, now()).unwrap()
    }

    fn view(&self, outcome: &ProposeOutcome) -> AgentsImportProposalView {
        self.list().into_iter().find(|v| v.id == outcome.proposal_id).unwrap()
    }

    fn mutate(&self, mutation: WorkOutlineMutation) {
        self.service.mutate(&mutation).unwrap();
    }
}

fn write(path: &Path, text: &str) {
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    std::fs::write(path, text).unwrap();
}

fn args(clause: &Clause) -> ProposeArgs {
    ProposeArgs {
        path: clause.path.clone(),
        start_line: clause.start_line,
        end_line: clause.end_line,
        content_hash: clause.content_hash.clone(),
        target: clause.target().as_str().to_owned(),
        directive_kind: None,
        text: format!("Condensed: {}", clause.text.lines().next().unwrap_or_default()),
    }
}

fn by_target(clauses: &[Clause], target: ImportTargetKind) -> Vec<&Clause> {
    clauses.iter().filter(|c| c.target() == target).collect()
}

#[test]
fn agents_file_import_splits_markdown_into_one_clause_per_item_or_paragraph() {
    let clauses = markdown_clauses(Path::new("/r/CLAUDE.md"), REPO_CLAUDE, AgentsFileKind::RepoInstructions, Some(SPACE));
    let spans: Vec<(u32, u32)> = clauses.iter().map(|c| (c.start_line, c.end_line)).collect();
    // Frontmatter, the heading, the "Build rules:" lead-in and the comment are
    // not clauses; the fence stays with the item before it.
    assert_eq!(spans, vec![(7, 7), (8, 13)], "{clauses:#?}");
    assert_eq!(clauses[0].text, "- Use nextest for tests.");
    assert!(clauses[1].text.contains("It is part of every review.") && clauses[1].text.ends_with("```"));
    assert_eq!(clauses[0].citation(), "/r/CLAUDE.md#L7-L7");
    assert_eq!(clauses[0].content_hash, text_hash("- Use nextest for tests."));

    let user = markdown_clauses(Path::new("/h/CLAUDE.md"), USER_CLAUDE, AgentsFileKind::UserInstructions, None);
    assert_eq!(user.iter().map(|c| (c.start_line, c.end_line)).collect::<Vec<_>>(), vec![(3, 3), (4, 4), (6, 7)]);
}

#[test]
fn agents_file_import_reads_command_hooks_with_a_neutral_event() {
    let clauses = hook_clauses(Path::new("/h/settings.json"), SETTINGS, None);
    assert_eq!(clauses.len(), 1);
    let Payload::Hook(hook) = &clauses[0].payload else { panic!("a hook") };
    assert_eq!(hook.event, "preToolUse");
    assert_eq!(hook.matcher.as_deref(), Some("Bash"));
    assert_eq!((hook.command.as_str(), hook.timeout_secs), ("echo pre", Some(5)));
    assert_eq!(clauses[0].start_line, 5, "cited at the command's line");
    assert!(hook_clauses(Path::new("/x"), "{ not json", None).is_empty());
}

#[test]
fn agents_file_import_identical_hook_commands_each_cite_their_own_line() {
    let text = r#"{
  "hooks": {
    "Stop": [
      { "hooks": [ { "type": "command", "command": "notify" } ] }
    ],
    "PreToolUse": [
      { "matcher": "Bash", "hooks": [ { "type": "command", "command": "notify" } ] },
      { "matcher": "Bash", "hooks": [ { "type": "command", "command": "notify" } ] }
    ]
  }
}
"#;
    let clauses = hook_clauses(Path::new("/h/settings.json"), text, None);
    let mut cited: Vec<(String, u32)> = clauses
        .iter()
        .map(|c| match &c.payload {
            Payload::Hook(hook) => (hook.event.clone(), c.start_line),
            _ => panic!("a hook"),
        })
        .collect();
    cited.sort();
    assert_eq!(
        cited,
        [("preToolUse".to_owned(), 7), ("preToolUse".to_owned(), 8), ("stop".to_owned(), 4)]
    );
}

#[test]
fn agents_file_import_flags_a_skill_name_mast_cannot_store() {
    let dir = tempfile::tempdir().unwrap();
    let skill = dir.path().join("my skill");
    std::fs::create_dir_all(&skill).unwrap();
    std::fs::write(skill.join("SKILL.md"), "---\ndescription: x\n---\nbody\n").unwrap();
    let clause = skill_clause(&skill, None).unwrap();
    let Payload::Skill(payload) = &clause.payload else { panic!("a skill") };
    assert_eq!(payload.name, "my skill");
    assert!(payload.problem.as_deref().is_some_and(|p| p.contains("must be 1 to")), "{:?}", payload.problem);
}

#[tokio::test(flavor = "multi_thread")]
async fn agents_file_import_fixture_home_gives_one_proposal_per_clause_and_a_second_run_none() {
    let rig = Rig::new();
    let first = rig.prepare();
    let fresh = &first.fresh;
    assert_eq!(first.already_proposed, 0);
    assert_eq!(by_target(fresh, ImportTargetKind::MastGlobal).len(), 3, "{fresh:#?}");
    assert_eq!(by_target(fresh, ImportTargetKind::SpaceInstruction).len(), 2);
    assert_eq!(by_target(fresh, ImportTargetKind::Directive).len(), 2, "the rule and the memory note");
    assert_eq!(by_target(fresh, ImportTargetKind::UserSkill).len(), 1);
    assert_eq!(by_target(fresh, ImportTargetKind::UserHook).len(), 1);
    assert_eq!(fresh.len(), 9);
    assert!(fresh.iter().all(|c| !c.path.ends_with("MEMORY.md")), "the memory index is not a clause");
    let prompt = worker_prompt(fresh, &Default::default());
    for clause in fresh {
        assert!(prompt.contains(&clause.content_hash), "the prompt cites every clause");
    }

    let outcomes = rig.propose_all(fresh);
    assert!(outcomes.iter().all(|o| o.status == "proposed"));
    let list = rig.list();
    assert_eq!(list.len(), 9, "exactly one proposal per clause");
    for (clause, outcome) in fresh.iter().zip(&outcomes) {
        let view = list.iter().find(|v| v.id == outcome.proposal_id).unwrap();
        assert_eq!((view.path.as_str(), view.start_line, view.end_line), (clause.path.as_str(), clause.start_line, clause.end_line));
        assert_eq!(view.content_hash, clause.content_hash);
        assert_eq!(view.state, ImportProposalState::Pending);
        assert_eq!(view.suggested_placement, None, "no TypeSafe key in tests: no suggestion");
    }
    // The proposals carry their citation.
    let snapshot = rig.service.snapshot(SPACE);
    assert_eq!(snapshot.instruction_proposals.len(), 5);
    assert!(snapshot.instruction_proposals.iter().all(|p| p.rationale.as_deref().is_some_and(|r| r.contains("#L"))));
    let directives = rig.host.directive_views(SPACE, now());
    assert_eq!(directives.len(), 2);
    assert!(directives.iter().all(|d| matches!(&d.source, DirectiveSource::Import { locator } if locator.starts_with("agentsFile:"))));

    let second = rig.prepare();
    assert!(second.fresh.is_empty(), "{:#?}", second.fresh);
    assert_eq!(second.already_proposed, 9);
    // A retried call writes nothing new.
    assert_eq!(rig.propose(&fresh[0]).unwrap().status, "alreadyProposed");
    assert_eq!(rig.list().len(), 9);
}

#[tokio::test(flavor = "multi_thread")]
async fn agents_file_import_changes_no_store_until_approval() {
    let rig = Rig::new();
    let fresh = rig.prepare().fresh;
    rig.propose_all(&fresh);
    let snapshot = rig.service.snapshot(SPACE);
    assert!(snapshot.instructions.is_empty(), "no Space instruction in force");
    assert!(rig.host.mast_global_instructions().is_empty(), "no Mast-global instruction in force");
    assert!(rig.host.directive_views(SPACE, now()).iter().all(|d| !d.approved));
    let (skills, hooks) = rig.host.user_config_rows();
    assert!(skills.is_empty() && hooks.is_empty(), "no skill or hook until approved");

    // Approving a Space instruction proposal puts it in force.
    let space_clause = by_target(&fresh, ImportTargetKind::SpaceInstruction)[0];
    let outcome = rig.propose(space_clause).unwrap();
    let proposal_id = rig.view(&outcome).written_id.unwrap();
    rig.mutate(WorkOutlineMutation::ApproveWorkItemInstructionProposal(ApproveWorkItemInstructionProposalParams {
        proposal_id,
        approved_text: "Use nextest.".into(),
        placement: None,
        allow_stale: false,
        project_only: false,
        operation_id: "approve-1".into(),
    }));
    assert_eq!(rig.service.snapshot(SPACE).instructions.len(), 1);
    assert_eq!(rig.view(&outcome).state, ImportProposalState::Approved);
}

#[tokio::test(flavor = "multi_thread")]
async fn agents_file_import_never_proposes_a_rejected_span_again() {
    let rig = Rig::new();
    let fresh = rig.prepare().fresh;
    let outcomes = rig.propose_all(&fresh);
    let space = fresh.iter().position(|c| c.target() == ImportTargetKind::SpaceInstruction).unwrap();
    let directive = fresh.iter().position(|c| c.target() == ImportTargetKind::Directive).unwrap();
    let hook = fresh.iter().position(|c| c.target() == ImportTargetKind::UserHook).unwrap();

    rig.mutate(WorkOutlineMutation::RejectWorkItemInstructionProposal(RejectWorkItemInstructionProposalParams {
        proposal_id: outcomes[space].written_id.clone().unwrap(),
        reason: Some("no".into()),
        operation_id: "reject-1".into(),
    }));
    rig.mutate(WorkOutlineMutation::ReviewDirectives(Box::new(ReviewDirectivesParams {
        space_id: SPACE.into(),
        project_item_id: None,
        review_id: None,
        decisions: vec![DirectiveDecision {
            directive_id: outcomes[directive].written_id.clone().unwrap(),
            action: DirectiveDecisionAction::Reject,
            text: None,
            supersedes: None,
            reason: Some("no".into()),
            expires_at: None,
        }],
        accept_all: None,
        operation_id: "reject-2".into(),
    })));
    rig.import.review(&rig.service, &rig.host, &outcomes[hook].proposal_id, false, now()).unwrap();

    for index in [space, directive, hook] {
        assert_eq!(rig.view(&outcomes[index]).state, ImportProposalState::Rejected, "{index}");
    }
    let again = rig.prepare();
    assert!(again.fresh.is_empty());
    assert_eq!(rig.propose(&fresh[space]).unwrap().status, "alreadyProposed");
    assert!(rig.import.review(&rig.service, &rig.host, &outcomes[hook].proposal_id, true, now()).is_err(), "reviewed once");
}

#[tokio::test(flavor = "multi_thread")]
async fn agents_file_import_shows_source_changed_and_proposes_only_the_edited_span() {
    let rig = Rig::new();
    let fresh = rig.prepare().fresh;
    let outcomes = rig.propose_all(&fresh);
    let rule = fresh.iter().position(|c| c.kind == AgentsFileKind::Rule).unwrap();
    rig.mutate(WorkOutlineMutation::ReviewDirectives(Box::new(ReviewDirectivesParams {
        space_id: SPACE.into(),
        project_item_id: None,
        review_id: None,
        decisions: vec![DirectiveDecision {
            directive_id: outcomes[rule].written_id.clone().unwrap(),
            action: DirectiveDecisionAction::Approve,
            text: None,
            supersedes: None,
            reason: None,
            expires_at: None,
        }],
        accept_all: None,
        operation_id: "approve-rule".into(),
    })));
    assert_eq!(rig.view(&outcomes[rule]).state, ImportProposalState::Approved);
    assert!(!rig.view(&outcomes[rule]).source_changed);

    write(Path::new(&fresh[rule].path), "Prefer short, plain module names.\n");
    let after = rig.prepare();
    assert_eq!(after.fresh.len(), 1, "only the edited span is new: {:#?}", after.fresh);
    assert_eq!(after.fresh[0].path, fresh[rule].path);
    assert_eq!(after.source_changed.len(), 1);
    assert_eq!(after.source_changed[0].id, outcomes[rule].proposal_id);
    assert!(after.source_changed[0].source_changed);
    assert_eq!(after.source_changed[0].text, "Condensed: Prefer short module names.", "the approved copy is kept");

    // A citation of the old text no longer matches the file.
    let mut old = args(&fresh[rule]);
    old.content_hash = text_hash("Prefer something else.");
    assert!(rig.import.propose(&rig.service, &rig.host, &rig.worker, &old, now()).is_err());
}

#[tokio::test(flavor = "multi_thread")]
async fn agents_file_import_approves_skills_and_hooks_and_a_reimport_keeps_the_users_settings() {
    let rig = Rig::new();
    let fresh = rig.prepare().fresh;
    let skill = by_target(&fresh, ImportTargetKind::UserSkill)[0].clone();
    let hook = by_target(&fresh, ImportTargetKind::UserHook)[0].clone();
    let skill_outcome = rig.propose(&skill).unwrap();
    let hook_outcome = rig.propose(&hook).unwrap();
    assert!(rig.host.user_config_rows().0.is_empty());

    let skill_view = rig.import.review(&rig.service, &rig.host, &skill_outcome.proposal_id, true, now()).unwrap();
    let hook_view = rig.import.review(&rig.service, &rig.host, &hook_outcome.proposal_id, true, now()).unwrap();
    assert_eq!((skill_view.state, hook_view.state), (ImportProposalState::Approved, ImportProposalState::Approved));
    let (skills, hooks) = rig.host.user_config_rows();
    assert_eq!(skills.len(), 1);
    assert_eq!((skills[0].name.as_str(), skills[0].description.as_str()), ("fmt", "Format the tree"));
    assert_eq!(hooks.len(), 1);
    assert_eq!((hooks[0].event.as_str(), hooks[0].command.as_str()), ("preToolUse", "echo pre"));

    // The user turns both off; then the sources change and are imported again.
    let actor = rig.service.local_user();
    rig.host
        .update_user_hook(&UpdateUserHookParams { id: hooks[0].id.clone(), enabled: Some(false), ..Default::default() }, &actor)
        .unwrap();
    let off = PutUserSkillParams {
        id: Some(skills[0].id.clone()),
        operation_id: "user-off".into(),
        name: skills[0].name.clone(),
        description: skills[0].description.clone(),
        enabled: false,
        harnesses: skills[0].harnesses.clone(),
        files: vec![SkillFileInput { path: "SKILL.md".into(), content: SKILL.into(), executable: false }],
        source: Some(skills[0].meta.source.clone()),
    };
    rig.host.put_user_skill(&off, &actor).unwrap();

    write(&rig.home().join(".claude/skills/fmt/SKILL.md"), &SKILL.replace("Run the formatter.", "Run cargo fmt."));
    write(&rig.home().join(".claude/settings.json"), &SETTINGS.replace("echo pre", "echo before"));
    let again = rig.prepare();
    // Only the skill and hook were proposed here; the text clauses are still new.
    let edited: Vec<&Clause> =
        again.fresh.iter().filter(|c| matches!(c.payload, Payload::Skill(_) | Payload::Hook(_))).collect();
    assert_eq!(edited.len(), 2, "{:#?}", again.fresh);
    assert_eq!(again.fresh.len(), fresh.len(), "the edited skill and hook, and the unproposed text clauses");
    assert_eq!(again.source_changed.len(), 2);
    for clause in edited {
        let outcome = rig.propose(clause).unwrap();
        rig.import.review(&rig.service, &rig.host, &outcome.proposal_id, true, now()).unwrap();
    }
    let (skills, hooks) = rig.host.user_config_rows();
    let live_skills: Vec<_> = skills.iter().filter(|s| s.meta.archived_at.is_none()).collect();
    let live_hooks: Vec<_> = hooks.iter().filter(|h| h.meta.archived_at.is_none()).collect();
    assert_eq!(live_skills.len(), 1, "the skill row is updated in place");
    assert_eq!(live_hooks.len(), 1, "the old hook row is archived");
    assert_eq!(live_hooks[0].command, "echo before");
    // Kept (both still off) while the policy keeps the user's settings.
    let kept = reimport_setting(true, false);
    assert_eq!((!live_skills[0].enabled, !live_hooks[0].enabled), (kept, kept), "the user's settings follow the policy");
}

#[tokio::test(flavor = "multi_thread")]
async fn agents_file_import_refuses_a_non_worker_and_a_wrong_target() {
    let rig = Rig::new();
    let fresh = rig.prepare().fresh;
    let clause = &fresh[0];
    assert!(rig.import.propose(&rig.service, &rig.host, "someone-else", &args(clause), now()).is_err());
    assert!(!rig.import.is_worker("someone-else") && rig.import.is_worker(&rig.worker));
    let mut wrong = args(clause);
    wrong.target = "directive".into();
    assert!(rig.propose_with(&wrong).is_err());
    let mut lines = args(clause);
    lines.end_line += 1;
    assert!(rig.propose_with(&lines).is_err());
    let rule = fresh.iter().find(|c| c.kind == AgentsFileKind::Rule).unwrap();
    let mut over = args(rule);
    over.directive_kind = Some("override".into());
    assert!(rig.propose_with(&over).is_err(), "an imported rule is never an override");
    assert!(rig.list().is_empty(), "nothing recorded");
}

#[tokio::test(flavor = "multi_thread")]
async fn agents_file_import_flags_an_over_budget_proposal_without_refusing_it() {
    let rig = Rig::new();
    let fresh = rig.prepare().fresh;
    let global = by_target(&fresh, ImportTargetKind::MastGlobal)[0];
    let mut long = args(global);
    long.text = "word ".repeat(400);
    let outcome = rig.propose_with(&long).unwrap();
    assert_eq!(outcome.status, "proposed");
    assert!(outcome.over_budget.as_deref().is_some_and(|f| f.contains("clipped")), "{outcome:?}");
    let view = rig.view(&outcome);
    assert_eq!(view.text.chars().count(), mast_proto::user_config::limits::MAX_INSTRUCTION_CHARS);
    assert!(view.over_budget.is_some());
}

impl Rig {
    fn propose_with(&self, args: &ProposeArgs) -> Result<ProposeOutcome, String> {
        self.import.propose(&self.service, &self.host, &self.worker, args, now())
    }

    fn complete_item(&self, id: &str) {
        self.mutate(WorkOutlineMutation::UpdateWorkItem(mast_proto::UpdateWorkItemParams {
            work_item_id: id.to_owned(),
            changes: mast_proto::WorkItemChanges {
                status: Some(mast_proto::WorkItemStatus::Completed),
                ..Default::default()
            },
            operation_id: format!("complete-{id}"),
        }));
    }

    fn run_item(&self) -> mast_proto::WorkItemView {
        self.items_titled_import().into_iter().find(|i| i.id == self.run.work_item_id).unwrap()
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn agents_file_import_a_second_click_mid_run_returns_the_live_run() {
    let rig = Rig::new();
    let fresh = rig.prepare().fresh;
    let first = rig.propose(&fresh[0]).unwrap();
    assert_eq!(first.remaining, fresh.len() as u32 - 1);
    // Import again: the fresh clauses are now one fewer, but the run is live.
    let after = rig.prepare().fresh;
    assert_eq!(after.len(), fresh.len() - 1);
    let again = rig.import.start_run(&rig.service, DEVICE, SPACE, &after, &[], now(), |_, _| false).unwrap();
    assert!(again.existing);
    assert_eq!(
        (&again.work_item_id, &again.chat_id, &again.chat_operation_id),
        (&rig.run.work_item_id, &rig.run.chat_id, &rig.run.chat_operation_id)
    );
    assert_eq!(rig.items_titled_import().len(), 1, "no new item");
    assert_eq!(rig.import.load().unwrap().workers.len(), 1, "no new worker");
}

#[tokio::test(flavor = "multi_thread")]
async fn agents_file_import_a_source_changed_mid_run_still_completes_the_run() {
    let rig = Rig::new();
    let fresh = rig.prepare().fresh;
    let rule = fresh.iter().position(|c| c.kind == AgentsFileKind::Rule).unwrap();
    let others: Vec<&Clause> = fresh.iter().enumerate().filter(|(i, _)| *i != rule).map(|(_, c)| c).collect();
    let (last, rest) = others.split_last().unwrap();
    for clause in rest {
        rig.propose(clause).unwrap();
    }
    // The rule's file changes before the worker gets to it.
    write(Path::new(&fresh[rule].path), "Prefer plain module names.\n");
    let outcome = rig.propose(last).unwrap();
    assert_eq!(outcome.remaining, 0, "the changed clause counts as resolved");
    assert_eq!(rig.run_item().status, mast_proto::WorkItemStatus::Completed);
}

#[tokio::test(flavor = "multi_thread")]
async fn agents_file_import_a_refused_stale_citation_completes_the_run() {
    let rig = Rig::new();
    let fresh = rig.prepare().fresh;
    let rule = fresh.iter().position(|c| c.kind == AgentsFileKind::Rule).unwrap();
    for (i, clause) in fresh.iter().enumerate() {
        if i != rule {
            rig.propose(clause).unwrap();
        }
    }
    assert_ne!(rig.run_item().status, mast_proto::WorkItemStatus::Completed);
    // The worker's last clause changed under it: refused, and the run ends.
    write(Path::new(&fresh[rule].path), "Prefer plain module names.\n");
    assert!(rig.propose(&fresh[rule]).is_err());
    assert_eq!(rig.run_item().status, mast_proto::WorkItemStatus::Completed);
    // The edited text is a new clause for the next run.
    assert_eq!(rig.prepare().fresh.len(), 1);
}

const SIBLING_HOOKS: &str = r#"{
  "hooks": {
    "PreToolUse": [
      { "matcher": "Bash", "hooks": [
        { "type": "command", "command": "echo one" },
        { "type": "command", "command": "echo two" }
      ] }
    ]
  }
}
"#;

#[tokio::test(flavor = "multi_thread")]
async fn agents_file_import_sibling_hooks_in_one_group_are_separate_rows() {
    let rig = Rig::new();
    write(&rig.home().join(".claude/settings.json"), SIBLING_HOOKS);
    let fresh = rig.prepare().fresh;
    let hooks = by_target(&fresh, ImportTargetKind::UserHook);
    assert_eq!(hooks.len(), 2);
    assert_ne!(hooks[0].locator(), hooks[1].locator(), "each command has its own locator");
    let first = rig.propose(hooks[0]).unwrap();
    let second = rig.propose(hooks[1]).unwrap();

    rig.import.review(&rig.service, &rig.host, &first.proposal_id, true, now()).unwrap();
    let live = |rig: &Rig| -> Vec<String> {
        let mut commands: Vec<String> = rig
            .host
            .user_config_rows()
            .1
            .into_iter()
            .filter(|h| h.meta.archived_at.is_none())
            .map(|h| h.command)
            .collect();
        commands.sort();
        commands
    };
    assert_eq!(live(&rig), vec!["echo one"]);
    rig.import.review(&rig.service, &rig.host, &second.proposal_id, true, now()).unwrap();
    assert_eq!(live(&rig), vec!["echo one", "echo two"], "approving the sibling archives nothing");
}

fn live_hook_commands(rig: &Rig) -> Vec<String> {
    let mut commands: Vec<String> = rig
        .host
        .user_config_rows()
        .1
        .into_iter()
        .filter(|h| h.meta.archived_at.is_none())
        .map(|h| h.command)
        .collect();
    commands.sort();
    commands
}

#[tokio::test(flavor = "multi_thread")]
async fn agents_file_import_a_hook_inserted_before_an_approved_one_never_archives_it() {
    for approve_inserted in [true, false] {
        let rig = Rig::new();
        let fresh = rig.prepare().fresh;
        let a = by_target(&fresh, ImportTargetKind::UserHook)[0].clone();
        let outcome = rig.propose(&a).unwrap();
        rig.import.review(&rig.service, &rig.host, &outcome.proposal_id, true, now()).unwrap();
        assert_eq!(live_hook_commands(&rig), vec!["echo pre"]);

        // Hook B goes in ahead of A, in A's own event and matcher.
        write(
            &rig.home().join(".claude/settings.json"),
            &SETTINGS.replace(
                r#"[ { "type": "command", "command": "echo pre""#,
                r#"[ { "type": "command", "command": "echo first" }, { "type": "command", "command": "echo pre""#,
            ),
        );
        let again = rig.prepare().fresh;
        let hooks = by_target(&again, ImportTargetKind::UserHook);
        assert_eq!(hooks.len(), 1, "A is unchanged, only B is new: {hooks:#?}");
        assert!(matches!(&hooks[0].payload, Payload::Hook(h) if h.command == "echo first"));
        let b = rig.propose(hooks[0]).unwrap();
        rig.import.review(&rig.service, &rig.host, &b.proposal_id, approve_inserted, now()).unwrap();
        let expected: Vec<&str> = if approve_inserted { vec!["echo first", "echo pre"] } else { vec!["echo pre"] };
        assert_eq!(live_hook_commands(&rig), expected, "A stays (approved B: {approve_inserted})");
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn agents_file_import_keeps_and_backs_up_a_ledger_that_does_not_parse() {
    let rig = Rig::new();
    let fresh = rig.prepare().fresh;
    let hook = by_target(&fresh, ImportTargetKind::UserHook)[0];
    let outcome = rig.propose(hook).unwrap();
    rig.import.review(&rig.service, &rig.host, &outcome.proposal_id, false, now()).unwrap();

    let good = std::fs::read(rig.ledger_path()).unwrap();
    let mut broken = good.clone();
    broken.extend_from_slice(b"\n{ truncated");
    std::fs::write(rig.ledger_path(), &broken).unwrap();

    let error = rig.import.prepare(&rig.service, &rig.host, now()).unwrap_err();
    assert!(error.contains("does not parse") && error.contains(".bak"), "{error}");
    assert!(rig.import.list(&rig.service, &rig.host, now()).is_err());
    assert!(rig.propose(&fresh[0]).is_err(), "nothing is written over it");
    assert!(rig.import.start_run(&rig.service, DEVICE, SPACE, &fresh, &[], now(), |_, _| false).is_err());
    assert_eq!(std::fs::read(rig.ledger_path()).unwrap(), broken, "the ledger is left as it was");
    let backups: Vec<PathBuf> = std::fs::read_dir(rig.dir.path().join("data"))
        .unwrap()
        .flatten()
        .map(|e| e.path())
        .filter(|p| p.to_string_lossy().ends_with(".bak"))
        .collect();
    assert_eq!(backups.len(), 1, "one backup per distinct content: {backups:?}");
    assert_eq!(std::fs::read(&backups[0]).unwrap(), broken);

    // Repaired, the rejected span is still rejected and never proposed again.
    std::fs::write(rig.ledger_path(), &good).unwrap();
    assert_eq!(rig.view(&outcome).state, ImportProposalState::Rejected);
    assert!(rig.prepare().fresh.iter().all(|c| c.content_hash != hook.content_hash));
}

#[tokio::test(flavor = "multi_thread")]
async fn agents_file_import_reads_a_ledger_written_by_a_later_version() {
    let rig = Rig::new();
    let mut ledger: serde_json::Value = serde_json::from_slice(&std::fs::read(rig.ledger_path()).unwrap()).unwrap();
    ledger["spans"] = serde_json::json!([{
        "id": "agents-import:future", "path": "/x", "startLine": 1, "endLine": 1, "contentHash": "h",
        "fileKind": "rule", "target": "directive", "text": "t", "createdAtMs": 1,
        "written": { "kind": "somethingNew" }
    }]);
    std::fs::write(rig.ledger_path(), serde_json::to_vec(&ledger).unwrap()).unwrap();
    let list = rig.list();
    assert_eq!(list.len(), 1, "an unknown row is kept, not dropped");
}

#[tokio::test(flavor = "multi_thread")]
async fn agents_file_import_a_retried_start_reuses_the_run() {
    let rig = Rig::new();
    let fresh = rig.prepare().fresh;
    assert!(!rig.run.existing);
    let again = rig.import.start_run(&rig.service, DEVICE, SPACE, &fresh, &[], now(), |_, _| false).unwrap();
    assert!(again.existing);
    assert_eq!(
        (&again.work_item_id, &again.chat_id, &again.chat_operation_id),
        (&rig.run.work_item_id, &rig.run.chat_id, &rig.run.chat_operation_id)
    );
    assert_eq!(rig.items_titled_import().len(), 1, "one item for a double click");
    assert_eq!(rig.import.load().unwrap().workers.len(), 1, "one worker for a double click");
}

#[tokio::test(flavor = "multi_thread")]
async fn agents_file_import_completes_the_runs_item_when_every_clause_is_proposed() {
    let rig = Rig::new();
    let fresh = rig.prepare().fresh;
    let outcomes = rig.propose_all(&fresh);
    let remaining: Vec<u32> = outcomes.iter().map(|o| o.remaining).collect();
    let expected: Vec<u32> = (0..fresh.len() as u32).rev().collect();
    assert_eq!(remaining, expected, "the worker sees what is left");
    let item = rig.items_titled_import().into_iter().find(|i| i.id == rig.run.work_item_id).unwrap();
    assert_eq!(item.status, mast_proto::WorkItemStatus::Completed);
    let worker = rig.import.load().unwrap().workers.into_iter().find(|w| w.chat_id == rig.worker).unwrap();
    assert!(worker.completed_at_ms.is_some());

    // A later run of the same clauses is a new run, not the finished one.
    let next = rig.import.start_run(&rig.service, DEVICE, SPACE, &fresh, &[], now(), |_, _| false).unwrap();
    assert!(!next.existing);
    assert_ne!(next.chat_id, rig.run.chat_id);
    assert_ne!(next.work_item_id, rig.run.work_item_id);
}

#[tokio::test(flavor = "multi_thread")]
async fn agents_file_import_skips_project_level_skills_and_hooks_with_a_note() {
    let rig = Rig::new();
    let project = rig.dir.path().join("proj");
    write(&project.join(".claude/skills/deploy/SKILL.md"), "---\nname: deploy\ndescription: Ship it\n---\n\nDeploy.\n");
    write(&project.join(".claude/settings.json"), SETTINGS);
    let prepared = rig.prepare();
    assert!(
        prepared.fresh.iter().all(|c| !c.path.starts_with(&*project.join(".claude/skills").to_string_lossy())
            && !c.path.ends_with("proj/.claude/settings.json")),
        "{:#?}",
        prepared.fresh
    );
    assert_eq!(by_target(&prepared.fresh, ImportTargetKind::UserSkill).len(), 1, "the user-level skill stays");
    assert_eq!(by_target(&prepared.fresh, ImportTargetKind::UserHook).len(), 1, "the user-level hook stays");
    let skipped: Vec<&str> = prepared.skipped.iter().map(|s| s.path.as_str()).collect();
    assert_eq!(skipped.len(), 2, "{skipped:?}");
    assert!(skipped.iter().any(|p| p.ends_with("skills/deploy/SKILL.md")));
    assert!(skipped.iter().any(|p| p.ends_with("proj/.claude/settings.json")));
    assert!(prepared.skipped.iter().all(|s| s.note == PROJECT_LEVEL_SKIPPED_NOTE));

    // The run's item says what was skipped. (The rig's run is completed
    // first: a live run would be returned as it is.)
    rig.complete_item(&rig.run.work_item_id);
    let run = rig
        .import
        .start_run(&rig.service, DEVICE, SPACE, &prepared.fresh, &prepared.skipped, now(), |_, _| false)
        .unwrap();
    assert!(!run.existing);
    let item = rig.items_titled_import().into_iter().find(|i| i.id == run.work_item_id).unwrap();
    assert!(item.description.as_deref().is_some_and(|d| d.contains(PROJECT_LEVEL_SKIPPED_NOTE)));
}

#[tokio::test(flavor = "multi_thread")]
async fn agents_file_import_a_directive_is_neither_in_force_nor_rendered_until_approved() {
    use mast_proto::directives_render::{BlockOptions, render_directive_block};
    let rig = Rig::new();
    let fresh = rig.prepare().fresh;
    let clause = by_target(&fresh, ImportTargetKind::Directive)[0].clone();
    let outcome = rig.propose(&clause).unwrap();
    let id = outcome.written_id.clone().unwrap();
    let text = args(&clause).text;
    let rendered = |views: &[DirectiveView]| {
        render_directive_block(views, None, &BlockOptions::default()).map(|b| b.text).unwrap_or_default()
    };

    let views = rig.host.directive_views(SPACE, now());
    let view = views.iter().find(|v| v.id == id).unwrap();
    assert!(!view.in_force() && !view.has_effect(), "{view:#?}");
    assert!(view.awaits_review());
    assert!(!views.iter().any(|v| v.id == id && v.in_force()), "not in the in-force set");
    assert!(!rendered(&views).contains(&text), "not rendered: {}", rendered(&views));

    rig.mutate(WorkOutlineMutation::ReviewDirectives(Box::new(ReviewDirectivesParams {
        space_id: SPACE.into(),
        project_item_id: None,
        review_id: None,
        decisions: vec![DirectiveDecision {
            directive_id: id.clone(),
            action: DirectiveDecisionAction::Approve,
            text: None,
            supersedes: None,
            reason: None,
            expires_at: None,
        }],
        accept_all: None,
        operation_id: "approve-import".into(),
    })));
    let views = rig.host.directive_views(SPACE, now());
    let view = views.iter().find(|v| v.id == id).unwrap();
    assert!(view.in_force() && view.has_effect() && view.approved, "{view:#?}");
    assert!(rendered(&views).contains(&text), "rendered once approved: {}", rendered(&views));
}

#[tokio::test(flavor = "multi_thread")]
async fn agents_file_import_flags_oversize_and_unreadable_files_as_skipped() {
    let rig = Rig::new();
    let big = rig.home().join(".codex/AGENTS.md");
    write(&big, &"- a rule\n".repeat((MAX_FILE_BYTES as usize / 9) + 10));
    let unreadable = rig.home().join(".gemini/GEMINI.md");
    std::fs::create_dir_all(unreadable.parent().unwrap()).unwrap();
    std::fs::write(&unreadable, [0xff, 0xfe, 0x00, 0x80]).unwrap();
    let prepared = rig.prepare();
    let note = |path: &Path| prepared.skipped.iter().find(|s| s.path == path.to_string_lossy()).map(|s| s.note.clone());
    assert!(note(&big).is_some_and(|n| n.contains("over the 512 KiB file limit")), "{:#?}", prepared.skipped);
    assert!(note(&unreadable).is_some_and(|n| n.starts_with("Not read:")), "{:#?}", prepared.skipped);
    assert!(prepared.fresh.iter().all(|c| c.path != big.to_string_lossy() && c.path != unreadable.to_string_lossy()));
}

#[tokio::test(flavor = "multi_thread")]
async fn agents_file_import_pending_memory_notes_stay_out_of_every_set() {
    let rig = Rig::new();
    let project = rig.dir.path().join("proj");
    let memory = rig.home().join(".claude/projects").join(memory::project_key(&project)).join("memory");
    for n in 0..44 {
        write(&memory.join(format!("feedback_{n}.md")), &format!("---\nname: n{n}\nmetadata:\n  type: feedback\n---\n\nKeep rule {n}.\n"));
    }
    let notes: Vec<Clause> =
        rig.prepare().fresh.into_iter().filter(|c| c.kind == AgentsFileKind::MemoryNote).collect();
    assert_eq!(notes.len(), 45, "{notes:#?}");
    let outcomes = rig.propose_all(&notes);
    let views = rig.host.directive_views(SPACE, now());
    assert_eq!(views.iter().filter(|v| v.is_pending_agents_file_import()).count(), 45);

    // Approving the last ones would overflow a set: flagged, not refused.
    let flag = outcomes.last().unwrap().over_budget.clone().unwrap_or_default();
    assert!(flag.contains("would make a directive set 45 entries"), "{flag}");
    assert!(outcomes[0].over_budget.is_none(), "{:?}", outcomes[0].over_budget);

    // The pending imports are in no set: the project's hand-off mints its
    // revision and raises no Consolidate notice.
    let project_item = rig.run.work_item_id.clone();
    for project in [None, Some(project_item.as_str())] {
        assert!(mast_proto::directives::current_entries(&views, project).is_empty());
    }
    let handoff = crate::directives::render::handoff_directives(&rig.host, SPACE, &project_item, None, now());
    if let Some(handoff) = &handoff {
        assert!(handoff.notice.is_none() && !handoff.overflow.any(), "{:?}", handoff.notice);
    }
    let recorded = crate::directives::render::record_generation(&rig.host, SPACE, Some(&project_item), &views);
    assert!(recorded.is_ok(), "{recorded:?}");
    let requests = rig.service.snapshot(SPACE).user_action_requests;
    assert!(
        !requests.iter().any(|r| r.dedupe_key.as_deref().is_some_and(|k| k.starts_with("directives-overflow"))),
        "no Consolidate notice: {requests:#?}"
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn agents_file_import_many_skipped_sources_fit_the_item_description() {
    let rig = Rig::new();
    let long = "d".repeat(400);
    let skipped: Vec<SkippedSource> = (0..300)
        .map(|n| SkippedSource {
            path: format!("/home/u/{long}/{n:03}/.claude/skills/s/SKILL.md"),
            note: PROJECT_LEVEL_SKIPPED_NOTE.to_owned(),
        })
        .collect();
    rig.complete_item(&rig.run.work_item_id);
    let fresh = rig.prepare().fresh;
    let run = rig.import.start_run(&rig.service, DEVICE, SPACE, &fresh, &skipped, now(), |_, _| false).unwrap();
    assert!(!run.existing);
    let item = rig.items_titled_import().into_iter().find(|i| i.id == run.work_item_id).unwrap();
    let description = item.description.unwrap_or_default();
    assert!(description.chars().count() <= mast_proto::work_outline::limits::MAX_DESCRIPTION_CHARS);
    assert!(description.contains("300 sources skipped"), "{description}");
    assert!(description.contains(&skipped[0].path), "the first ones are named");
    assert!(!description.contains(&skipped[DESCRIBED_SKIPPED].path), "the rest are a count");
    assert!(description.contains("more (listed in the import result)"), "{description}");
}

#[tokio::test(flavor = "multi_thread")]
async fn agents_file_import_a_run_whose_chat_ended_is_relaunched() {
    let rig = Rig::new();
    let fresh = rig.prepare().fresh;
    // The chat is still running: the click returns it.
    let same = rig.import.start_run(&rig.service, DEVICE, SPACE, &fresh, &[], now(), |_, _| false).unwrap();
    assert!(same.existing);
    // Its chat ended with clauses left: a new click launches a fresh run.
    let next = rig.import.start_run(&rig.service, DEVICE, SPACE, &fresh, &[], now(), |c, _| c == rig.worker).unwrap();
    assert!(!next.existing);
    assert_ne!(next.chat_id, rig.run.chat_id);
    assert_ne!(next.work_item_id, rig.run.work_item_id);
    let live: Vec<String> =
        rig.items_titled_import().into_iter().filter(|i| i.archived_at.is_none()).map(|i| i.id).collect();
    assert_eq!(live, vec![next.work_item_id.clone()], "the dead run's item is archived");
    let old = rig.import.load().unwrap().workers.into_iter().find(|w| w.chat_id == rig.worker).unwrap();
    assert!(old.completed_at_ms.is_some());
}

#[tokio::test(flavor = "multi_thread")]
async fn agents_file_import_a_decision_model_hint_reaches_only_directive_clauses() {
    use crate::decision_suggestions::{ClassificationHints, Placement, clause_subject};
    let rig = Rig::new();
    let fresh = rig.prepare().fresh;
    let inputs = classification_inputs(&fresh);
    assert_eq!(inputs.len(), 7, "text clauses only: no skill, no hook");
    let directive = by_target(&fresh, ImportTargetKind::Directive)[0];
    let global = by_target(&fresh, ImportTargetKind::MastGlobal)[0];
    let focus = Placement::Directive(DirectiveKind::Focus);
    let hints: ClassificationHints = [
        (clause_subject(&directive.path, &directive.content_hash), focus),
        (clause_subject(&global.path, &global.content_hash), focus),
    ]
    .into_iter()
    .collect();
    assert_eq!(classification_hint(directive, &hints), Some(DirectiveKind::Focus));
    // The target stays D-104's: a global instruction gets no directive kind.
    assert_eq!(classification_hint(global, &hints), None);
    let prompt = worker_prompt(&fresh, &hints);
    assert_eq!(prompt.matches("suggested directiveKind: focus").count(), 1, "{prompt}");
    assert!(!worker_prompt(&fresh, &Default::default()).contains("suggested directiveKind"));
}

#[test]
fn agents_file_import_setext_titles_are_not_clauses() {
    let text = "Title\n=====\n\nPara one.\n\nA two line\ntitle\n---\n\n- An item.\n\nAfter a blank\n\n---\n";
    let texts: Vec<String> =
        markdown_clauses(Path::new("/r/CLAUDE.md"), text, AgentsFileKind::RepoInstructions, None)
            .into_iter()
            .map(|c| c.text)
            .collect();
    assert_eq!(texts, vec!["Para one.", "- An item.", "After a blank"]);
}

#[test]
fn agents_file_import_a_memory_note_clause_leaves_out_its_frontmatter() {
    let clause = whole_file_clause(Path::new("/m/note.md"), NOTE, AgentsFileKind::MemoryNote, None).unwrap();
    assert_eq!(clause.text, "Use desktop slots a, b or c.");
    assert_eq!((clause.start_line, clause.end_line), (7, 7));
}

#[tokio::test(flavor = "multi_thread")]
async fn agents_file_import_reads_only_the_cited_file() {
    let rig = Rig::new();
    let spaces = rig.import.spaces(&rig.host);
    let full = scan(&rig.home(), &spaces);
    assert!(full.clauses.len() > 5);
    for clause in &full.clauses {
        let one = scan_paths(&rig.home(), &spaces, &BTreeSet::from([clause.path.clone()]));
        assert!(one.clauses.contains(clause), "{}", clause.path);
        assert!(one.clauses.iter().all(|c| c.path == clause.path));
    }
    let home = rig.home().to_string_lossy().into_owned();
    let not_sources = [
        "CLAUDE.md".to_owned(),
        format!("{home}/.claude/../.claude/CLAUDE.md"),
        format!("{home}/.claude/settings.local.json"),
        rig.dir.path().join("proj/README.md").to_string_lossy().into_owned(),
    ];
    write(&rig.dir.path().join("proj/README.md"), "- Not an agents file.\n");
    for path in not_sources {
        assert!(scan_paths(&rig.home(), &spaces, &BTreeSet::from([path.clone()])).clauses.is_empty(), "{path}");
    }
    let memory_index = full.clauses.iter().find(|c| c.kind == AgentsFileKind::MemoryNote).unwrap();
    let index = Path::new(&memory_index.path).with_file_name("MEMORY.md").to_string_lossy().into_owned();
    assert!(scan_paths(&rig.home(), &spaces, &BTreeSet::from([index])).clauses.is_empty());
}

#[tokio::test(flavor = "multi_thread")]
async fn agents_file_import_one_run_per_device_and_the_rest_queued() {
    let rig = Rig::new();
    let other = rig.dir.path().join("proj2");
    write(&other.join("CLAUDE.md"), "- Another Space's rule.\n");
    rig.host.create_space("sp-2", DEVICE, &other.to_string_lossy(), None, false).unwrap();
    let fresh = rig.prepare().fresh;
    let given = rig.import.load().unwrap().workers.iter().find(|w| w.chat_id == rig.worker).unwrap().clauses.len();
    let again = rig.import.start_run(&rig.service, DEVICE, "sp-2", &fresh, &[], now(), |_, _| false).unwrap();
    assert!(again.existing, "a live run in another Space is the device's run");
    assert_eq!(again.chat_id, rig.worker);
    assert_eq!(again.clauses as usize, given);
    assert_eq!(again.queued, 1, "the new Space's clause waits for the next run");
    assert_eq!(rig.run.queued, 0);
    assert_eq!(rig.run.clauses as usize, given);
}

#[tokio::test(flavor = "multi_thread")]
async fn agents_file_import_budget_does_not_count_the_proposal_twice() {
    let rig = Rig::new();
    let fresh = rig.prepare().fresh;
    let clause = by_target(&fresh, ImportTargetKind::SpaceInstruction)[0].clone();
    let mut proposal = args(&clause);
    proposal.text = "x".repeat(5_000);
    let outcome = rig.import.propose(&rig.service, &rig.host, &rig.worker, &proposal, now()).unwrap();
    assert_eq!(outcome.over_budget, None);
    let worker = rig.import.load().unwrap().workers.into_iter().find(|w| w.chat_id == rig.worker).unwrap();
    let op = write_operation_id(&clause.path, &clause.content_hash, clause.target());
    let fit = |op: &str| rig.import.fit(&rig.service, &rig.host, &clause, &worker, proposal.text.clone(), op, now()).1;
    assert_eq!(fit(&op), None, "a retry of the same proposal is not counted twice");
    assert!(fit("another-op").is_some_and(|f| f.contains("over the 9000-character budget")));
}

#[tokio::test(flavor = "multi_thread")]
async fn agents_file_import_a_broken_ledger_is_read_again_only_once_changed() {
    let rig = Rig::new();
    let baks = || {
        std::fs::read_dir(rig.dir.path().join("data"))
            .unwrap()
            .flatten()
            .filter(|e| e.file_name().to_string_lossy().ends_with(".bak"))
            .map(|e| e.path())
            .collect::<Vec<_>>()
    };
    std::fs::write(rig.ledger_path(), b"{ not json").unwrap();
    assert!(!rig.import.is_worker(&rig.worker));
    assert_eq!(baks().len(), 1);
    for bak in baks() {
        std::fs::remove_file(bak).unwrap();
    }
    assert!(!rig.import.is_worker(&rig.worker));
    assert!(baks().is_empty(), "the unchanged broken ledger is not read again");
    std::fs::write(rig.ledger_path(), b"{ still not json, longer").unwrap();
    assert!(!rig.import.is_worker(&rig.worker));
    assert_eq!(baks().len(), 1, "a changed ledger is read again");
}
