//! The peer fence: an agent on engine A that writes on a paired engine B through
//! `peer_call`, and the guarantees that make a hand-off safe around those writes
//! (docs/internal/handoff/peer-fence-expected-outcomes.md, "Cases and one named
//! test each"). Two real engines with disposable homes, B behind a loopback
//! listener, real git, and gated hooks instead of sleeps.
//!
//! Every test runs once with chats configured for Claude Code and once for Codex
//! on engine A, through `Tools::call_value` (reached as `Tools::call`).

use std::future::Future;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering::SeqCst};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use async_trait::async_trait;
use futures::StreamExt;
use futures::stream::BoxStream;
use mast_engine::peer_link::{
    CLIENT_ENGINE_LINK, CLIENT_MCP, PAIRING_PREFIX, PEER_PAIR_METHOD, PeerRegistry,
};
use mast_engine::peer_outbound::{Links, SavedPeer, save_links};
use mast_engine::{EngineCore, HarnessRegistry};
use mast_harness::{Harness, HarnessError, RunControls};
use mast_mcp::{Mast, Tools};
use mast_proto::{
    AgentEvent, DoneStatus, HarnessId, Model, ReasoningLevel, RunRequest, SteeringMode,
};
use mast_rpc::methods;
use serde_json::{Value, json};
use tokio::sync::Notify;

#[path = "../../../test_support/isolation.rs"]
mod test_isolation;

const SPACE_A: &str = "space-a";
const SPACE_B: &str = "space-b";
const PEER: &str = "fedora";

/// What a fake run does with a prompt: a prompt holding `HOLD-TURN` keeps the turn
/// open until it is released or interrupted; anything else completes at once.
struct Holding {
    id: HarnessId,
    prompts: Arc<Mutex<Vec<String>>>,
    release: Arc<Notify>,
    next_msg: AtomicUsize,
}

#[async_trait]
impl Harness for Holding {
    fn id(&self) -> HarnessId {
        self.id
    }
    fn display_name(&self) -> &str {
        "Fake"
    }
    fn supports_steering(&self) -> bool {
        false
    }
    fn steering_mode(&self) -> SteeringMode {
        SteeringMode::TurnBoundary
    }
    fn reasoning_levels(&self) -> &[ReasoningLevel] {
        &[ReasoningLevel::Medium]
    }
    async fn models(&self) -> Result<Vec<Model>, HarnessError> {
        Ok(vec![])
    }
    fn instruction_support(&self) -> mast_harness::InstructionSupport {
        mast_harness::InstructionSupport::Supported {
            channel: mast_harness::InstructionChannel::Test,
            replace_strategy: mast_harness::InstructionReplaceStrategy::RespawnResume,
            max_bytes: 64 * 1024,
        }
    }
    async fn run(
        &self,
        request: RunRequest,
        controls: RunControls,
    ) -> Result<BoxStream<'static, Result<AgentEvent, HarnessError>>, HarnessError> {
        self.prompts.lock().unwrap().push(request.prompt.clone());
        let id = self.id;
        let start = Ok(AgentEvent::SessionStarted {
            harness: id,
            model: "fake".into(),
            tools: vec![],
            cwd: request.cwd.clone(),
            session_id: "sess-fake".into(),
            assistant_message_id: format!("a-{}", self.next_msg.fetch_add(1, SeqCst) + 1),
            chat_id: None,
            space_id: None,
        });
        let hold = request.prompt.contains("HOLD-TURN");
        let release = self.release.clone();
        let interrupt = controls.interrupt.clone();
        let done = async move {
            let status = if hold {
                tokio::select! {
                    _ = interrupt.cancelled() => DoneStatus::Interrupted,
                    _ = release.notified() => DoneStatus::Completed,
                }
            } else {
                DoneStatus::Completed
            };
            Ok(AgentEvent::Done {
                status,
                result: None,
                error: None,
                session_id: Some("sess-fake".into()),
            })
        };
        Ok(futures::stream::iter(vec![start])
            .chain(futures::stream::once(done))
            .boxed())
    }
}

fn harness_name(id: HarnessId) -> &'static str {
    match id {
        HarnessId::Codex => "codex",
        _ => "claude-code",
    }
}

fn git(dir: &Path, args: &[&str]) -> String {
    let output = mast_harness::git_command()
        .args([
            "-c",
            "commit.gpgsign=false",
            "-c",
            "user.name=Test",
            "-c",
            "user.email=test@example.com",
            "-c",
            "init.defaultBranch=main",
        ])
        .args(args)
        .current_dir(dir)
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .output()
        .expect("git runs");
    assert!(
        output.status.success(),
        "git {args:?} in {}: {}",
        dir.display(),
        String::from_utf8_lossy(&output.stderr)
    );
    String::from_utf8_lossy(&output.stdout).trim().to_string()
}

async fn wait_until<F: FnMut() -> bool>(what: &str, mut ready: F) {
    let deadline = tokio::time::Instant::now() + Duration::from_secs(30);
    while !ready() {
        assert!(
            tokio::time::Instant::now() < deadline,
            "timed out waiting for {what}"
        );
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
}

/// A gate a test opens: B's keyed-call handler (or A's admitted-call hook) waits on it.
#[derive(Clone, Default)]
struct Gate {
    open: Arc<AtomicBool>,
    entered: Arc<AtomicUsize>,
}

impl Gate {
    fn closed() -> Gate {
        Gate::default()
    }
    fn open(&self) {
        self.open.store(true, SeqCst);
    }
    fn entered(&self) -> usize {
        self.entered.load(SeqCst)
    }
}

fn engine(
    root: &Path,
    name: &str,
    id: HarnessId,
    prompts: Arc<Mutex<Vec<String>>>,
    release: Arc<Notify>,
) -> EngineCore {
    let registry = HarnessRegistry::new();
    registry.register(Arc::new(Holding {
        id,
        prompts,
        release,
        next_msg: AtomicUsize::new(0),
    }));
    EngineCore::assemble(&root.join(name).join("data"), Arc::new(registry), id, None)
        .expect("engine core assembles")
}

async fn space_and_chat(
    core: &EngineCore,
    space: &str,
    path: &Path,
    harness: HarnessId,
    chat: Option<&str>,
) {
    let admin = mast_rpc::memory_client(core.rpc_service());
    admin
        .call(methods::MUTATE, json!({ "op": "createSpace", "spaceId": space, "deviceId": core.device_id, "path": path.to_string_lossy() }))
        .await
        .unwrap();
    if let Some(chat) = chat {
        admin
            .call(
                methods::MUTATE,
                json!({ "op": "createChat", "chatId": chat, "spaceId": space, "deviceId": core.device_id,
                        "config": { "harness": harness_name(harness), "model": null, "reasoning": null, "sandbox": "workspace-write" } }),
            )
            .await
            .unwrap();
    }
}

struct Fence {
    _tmp: tempfile::TempDir,
    harness: HarnessId,
    a: EngineCore,
    b: EngineCore,
    a_data: PathBuf,
    registry: Arc<PeerRegistry>,
    a_prompts: Arc<Mutex<Vec<String>>>,
    b_prompts: Arc<Mutex<Vec<String>>>,
    a_release: Arc<Notify>,
    listener: Option<tokio::task::JoinHandle<()>>,
    url: String,
    token: String,
    /// The Manager on A whose token makes the calls, its predecessor-to-be.
    manager: String,
    project: String,
}

impl Fence {
    /// A and B paired, B listening with its ledger started, B saved on A as `fedora`,
    /// and a Manager chat on A mid-turn (its turn is held) with a standing role.
    async fn start(harness: HarnessId) -> Fence {
        let tmp = tempfile::tempdir().unwrap();
        let root = std::fs::canonicalize(tmp.path()).unwrap();
        let a_prompts = Arc::new(Mutex::new(Vec::new()));
        let b_prompts = Arc::new(Mutex::new(Vec::new()));
        let a_release = Arc::new(Notify::new());
        let a = engine(&root, "a", harness, a_prompts.clone(), a_release.clone());
        let b = engine(
            &root,
            "b",
            harness,
            b_prompts.clone(),
            Arc::new(Notify::new()),
        );
        let a_repo = root.join("a").join("project");
        std::fs::create_dir_all(&a_repo).unwrap();
        git(&a_repo, &["init", "-q"]);
        std::fs::write(a_repo.join("base.txt"), "base\n").unwrap();
        git(&a_repo, &["add", "."]);
        git(&a_repo, &["commit", "-q", "-m", "base"]);
        let b_repo = root.join("b").join("project");
        git(
            &root,
            &[
                "clone",
                "-q",
                a_repo.to_str().unwrap(),
                b_repo.to_str().unwrap(),
            ],
        );
        space_and_chat(&a, SPACE_A, &a_repo, harness, None).await;
        space_and_chat(&b, SPACE_B, &b_repo, harness, Some("client-work")).await;

        let registry = PeerRegistry::open(&root.join("b").join("data")).unwrap();
        registry.start_ledger().unwrap();
        b.orchestrator_wakes.set_remote_reports(registry.clone());
        let listener = tokio::net::TcpListener::bind(("127.0.0.1", 0))
            .await
            .unwrap();
        let url = format!("ws://127.0.0.1:{}", listener.local_addr().unwrap().port());
        let listener = Some(tokio::spawn(mast_rpc::serve_ws_listener_authed(
            listener,
            registry.authenticator(b.rpc_service()),
        )));
        let code = registry.open_pairing().unwrap();
        let pairing = mast_rpc::connect_ws_bearer(&url, Some(&format!("{PAIRING_PREFIX}{code}")))
            .await
            .unwrap();
        let token = pairing
            .call(PEER_PAIR_METHOD, json!({ "label": "mac" }))
            .await
            .unwrap()["token"]
            .as_str()
            .unwrap()
            .to_string();

        let a_data = root.join("a").join("data");
        let mut fence = Fence {
            _tmp: tmp,
            harness,
            a,
            b,
            a_data,
            registry,
            a_prompts,
            b_prompts,
            a_release,
            listener,
            url,
            token,
            manager: String::new(),
            project: String::new(),
        };
        fence.save_link();
        fence.manager_world().await;
        fence
    }

    fn save_link(&self) {
        save_links(
            &self.a_data,
            &Links {
                peers: vec![SavedPeer {
                    name: PEER.into(),
                    url: self.url.clone(),
                    token: self.token.clone(),
                }],
            },
        )
        .unwrap();
    }

    fn forget_links(&self) {
        save_links(&self.a_data, &Links { peers: vec![] }).unwrap();
    }

    /// The project on A with a Manager (a standing-role chat) whose first turn is held.
    async fn manager_world(&mut self) {
        let admin = mast_rpc::memory_client(self.a.rpc_service());
        admin
            .call(methods::WORK_OUTLINE_MUTATE, json!({ "op": "createWorkItem", "spaceId": SPACE_A, "title": "Project", "operationId": "op-project" }))
            .await
            .unwrap();
        let project = mast_proto::derive_id("op-project", mast_proto::roles::ITEM);
        admin
            .call(methods::WORK_OUTLINE_MUTATE, json!({ "op": "updateWorkItem", "workItemId": project, "changes": { "isProject": true }, "operationId": "op-mark" }))
            .await
            .unwrap();
        let launch = mast_proto::CreateChatForWorkItemParams {
            work_item_id: project.clone(),
            initial_prompt: mast_proto::WorkItemPrompt {
                text: "Manage HOLD-TURN".into(),
                attachments: Vec::new(),
            },
            config: Some(mast_proto::ChatConfig {
                approval_rules: false,
                harness: self.harness,
                model: None,
                reasoning: None,
                model_options: Default::default(),
                sandbox: mast_proto::SandboxLevel::WorkspaceWrite,
                auto_approve: true,
            }),
            execution_override: None,
            worktree_choice: None,
            operation_id: "op-manager".into(),
            parent_chat_id: None,
            target_device_id: None,
            account_id: None,
            standing_role: Some(mast_proto::StandingRoleKind::Manager),
            launch_role: None,
        };
        admin
            .call(
                methods::CREATE_CHAT_FOR_WORK_ITEM,
                serde_json::to_value(&launch).unwrap(),
            )
            .await
            .unwrap();
        let manager = mast_proto::derive_id("op-manager", mast_proto::roles::CHAT);
        wait_until("the Manager role", || {
            self.a
                .workspace
                .standing_role_chat(mast_proto::StandingRoleKind::Manager, &project)
                .as_deref()
                == Some(manager.as_str())
        })
        .await;
        self.manager = manager;
        self.project = project;
    }

    /// The MCP server a run of `chat` on A gets: A's own engine, the run's token.
    fn tools_for(&self, chat: &str, run: &str) -> (Tools, impl Sized) {
        let lease = self
            .a
            .sessions
            .agent_tokens()
            .mint(chat, run, SPACE_A, &self.a.device_id);
        let tools = Tools::new(Arc::new(Mast::with_client(
            mast_rpc::memory_client(self.a.rpc_service()),
            Some(lease.token().to_owned()),
        )));
        (tools, lease)
    }

    /// The server a direct registration of B gets (`mast mcp --peer`).
    fn direct_tools(&self) -> Tools {
        Tools::new(Arc::new(Mast::new_peer(
            self.url.clone(),
            self.token.clone(),
        )))
    }

    /// A chat that already lives on B, with its own first turn done.
    async fn b_chat(&self, id: &str) {
        let admin = mast_rpc::memory_client(self.b.rpc_service());
        admin
            .call(
                methods::MUTATE,
                json!({ "op": "createChat", "chatId": id, "spaceId": SPACE_B, "deviceId": self.b.device_id,
                        "config": { "harness": harness_name(self.harness), "model": null, "reasoning": null, "sandbox": "workspace-write" } }),
            )
            .await
            .unwrap();
    }

    /// Hold every keyed call at B after it was admitted, until the gate opens.
    fn hold_b(&self, gate: &Gate) {
        let (open, entered) = (gate.open.clone(), gate.entered.clone());
        self.registry
            .ledger()
            .unwrap()
            .set_hook(Some(Arc::new(move |_key, _method| {
                let (open, entered) = (open.clone(), entered.clone());
                Box::pin(async move {
                    entered.fetch_add(1, SeqCst);
                    while !open.load(SeqCst) {
                        tokio::time::sleep(Duration::from_millis(10)).await;
                    }
                })
            })));
    }

    /// Hold the first `peer_call` of `chat` on A after it was admitted and counted, until the gate opens.
    fn hold_a(&self, chat: &str, gate: &Gate) {
        let (open, entered, chat) = (gate.open.clone(), gate.entered.clone(), chat.to_owned());
        self.a
            .sessions
            .agent_tokens()
            .manager_status()
            .set_test_hook(Some(Arc::new(move |event, who| {
                if event == "peer_call_admitted" && who == chat {
                    entered.fetch_add(1, SeqCst);
                    return !open.load(SeqCst);
                }
                false
            })));
    }

    /// Hand the Manager's role off through its own tools; the successor is the chat named.
    async fn hand_off(&self, tools: &Tools, key: &str, summary: &str) -> Result<String, String> {
        let handed = tools
            .call(
                "hand_off_orchestrator",
                json!({ "idempotencyKey": key, "summary": summary }),
            )
            .await?;
        Ok(handed["chatId"]
            .as_str()
            .expect("the hand-off names the successor")
            .to_string())
    }

    fn a_turns_with(&self, needle: &str) -> usize {
        self.a_prompts
            .lock()
            .unwrap()
            .iter()
            .filter(|p| p.contains(needle))
            .count()
    }

    fn b_chat_count(&self) -> usize {
        self.b.workspace.read_chats().unwrap().len()
    }

    fn held_by(&self, chat: &str) -> usize {
        self.a.sessions.agent_tokens().calls_in_flight(chat)
    }
}

/// Run `body` for Claude Code and then for Codex, each on a fresh pair of engines.
async fn for_both<F, Fut>(body: F)
where
    F: Fn(Fence) -> Fut,
    Fut: Future<Output = ()>,
{
    for harness in [HarnessId::ClaudeCode, HarnessId::Codex] {
        body(Fence::start(harness).await).await;
    }
}

fn create_on_b(key: &str) -> Value {
    json!({ "peer": PEER, "project": SPACE_B, "harness": "claude-code", "prompt": "peer work", "title": "peer chat", "idempotencyKey": key })
}

#[tokio::test(flavor = "multi_thread")]
async fn a_stale_predecessor_peer_call_is_refused_locally_and_reaches_no_peer() {
    for_both(|fence| async move {
        let gate = Gate::closed();
        fence.hold_b(&gate);
        let chats_before = fence.b_chat_count();
        let (old_tools, _old_lease) = fence.tools_for(&fence.manager, "run-old");
        let successor = fence.hand_off(&old_tools, "hand-off-stale", "Continue as the successor").await.unwrap();
        wait_until("the successor's first turn", || fence.a_turns_with("Continue as the successor") == 1).await;

        // The predecessor's call arrives after the commit: A refuses it, B never hears of it.
        let late = old_tools.call("create_chat", create_on_b("stale-create")).await.unwrap_err();
        assert!(!late.is_empty());
        assert_eq!(gate.entered(), 0, "nothing reached B");
        assert_eq!(fence.b_chat_count(), chats_before);
        assert_eq!(fence.held_by(&fence.manager), 0);

        // The successor, with the same peer, is not stale: its own errors, one per cause, record and count nothing.
        let (tools, _lease) = fence.tools_for(&successor, "run-new");
        let unsaved = tools.call("create_chat", json!({ "peer": "nowhere", "project": SPACE_B, "harness": "claude-code", "prompt": "x", "idempotencyKey": "unsaved" })).await.unwrap_err();
        assert!(unsaved.contains("nowhere"), "{unsaved}");
        fence.forget_links();
        let gone = tools.call("create_chat", create_on_b("link-gone")).await.unwrap_err();
        assert!(gone.contains(PEER), "{gone}");
        fence.save_link();
        assert_eq!(fence.registry.revoke("mac").unwrap(), 1);
        let revoked = tools.call("create_chat", create_on_b("pairing-revoked")).await.unwrap_err();
        assert!(!revoked.is_empty());
        assert_ne!(unsaved, gone, "each cause has its own error");
        assert_ne!(gone, revoked, "each cause has its own error");
        assert_eq!(gate.entered(), 0, "nothing was sent");
        assert_eq!(fence.b_chat_count(), chats_before, "nothing was recorded on B");
        assert_eq!(fence.held_by(&successor), 0, "no count is left");
        fence.a_release.notify_waiters();
    })
    .await;
}

/// A `createChat` mutation for B, as a client that is not the agent route would send it.
fn raw_create_chat(fence: &Fence, id: &str) -> Value {
    json!({ "op": "createChat", "chatId": id, "spaceId": SPACE_B, "deviceId": fence.b.device_id,
            "config": { "harness": harness_name(fence.harness), "model": null, "reasoning": null, "sandbox": "workspace-write" } })
}

/// A `peer_call` write the predecessor makes, running on its own task.
fn spawn_create(
    tools: &Arc<Tools>,
    key: &'static str,
) -> tokio::task::JoinHandle<Result<Value, String>> {
    let tools = tools.clone();
    tokio::spawn(async move { tools.call("create_chat", create_on_b(key)).await })
}

fn spawn_hand_off(
    tools: &Arc<Tools>,
    key: &'static str,
) -> tokio::task::JoinHandle<Result<Value, String>> {
    let tools = tools.clone();
    tokio::spawn(async move {
        tools
            .call(
                "hand_off_orchestrator",
                json!({ "idempotencyKey": key, "summary": "Continue as the successor" }),
            )
            .await
    })
}

async fn settle_briefly() {
    tokio::time::sleep(Duration::from_millis(400)).await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_direct_peer_registration_cannot_write_while_users_and_the_successor_still_can() {
    for_both(|fence| async move {
        let chats_before = fence.b_chat_count();
        let direct = fence.direct_tools();
        let offered: Vec<String> = direct
            .list()
            .into_iter()
            .map(|t| t.name.to_string())
            .collect();
        for write in [
            "create_chat",
            "send_message",
            "report_to_parent",
            "interrupt_chat",
            "respond_to_input",
            "archive_chat",
            "peer_push_branch",
        ] {
            assert!(
                !offered.iter().any(|name| name == write),
                "{write} is not offered on a direct registration"
            );
        }
        assert!(
            direct.call("list_chats", json!({})).await.is_ok(),
            "reads still work"
        );
        assert!(
            direct
                .call("create_chat", create_on_b("direct-create"))
                .await
                .is_err()
        );

        // B itself refuses an untagged client and an MCP-tagged one, for a Manager that was handed off and one that was not.
        for round in 0..2 {
            for tag in [None, Some(CLIENT_MCP)] {
                let raw = mast_rpc::connect_ws_peer(&fence.url, Some(&fence.token), tag)
                    .await
                    .unwrap();
                assert!(
                    raw.call(
                        methods::MUTATE,
                        raw_create_chat(&fence, &format!("raw-{round}"))
                    )
                    .await
                    .is_err(),
                    "B refuses {tag:?}"
                );
            }
            if round == 0 {
                let (tools, _lease) = fence.tools_for(&fence.manager, "run-old");
                fence
                    .hand_off(&tools, "hand-off-direct", "Continue as the successor")
                    .await
                    .unwrap();
                wait_until("the successor's first turn", || {
                    fence.a_turns_with("Continue as the successor") == 1
                })
                .await;
            }
        }
        assert_eq!(fence.b_chat_count(), chats_before, "no direct write landed");

        // The user's call over the engine's own link works.
        let link =
            mast_rpc::connect_ws_peer(&fence.url, Some(&fence.token), Some(CLIENT_ENGINE_LINK))
                .await
                .unwrap();
        link.call(methods::MUTATE, raw_create_chat(&fence, "user-chat"))
            .await
            .unwrap();
        assert_eq!(fence.b_chat_count(), chats_before + 1);

        // So does the successor's peer_call.
        let successor = fence
            .a
            .workspace
            .standing_role_chat(mast_proto::StandingRoleKind::Manager, &fence.project)
            .unwrap();
        let (tools, _lease) = fence.tools_for(&successor, "run-new");
        tools
            .call("create_chat", create_on_b("successor-create"))
            .await
            .unwrap();
        assert_eq!(fence.b_chat_count(), chats_before + 2);
        fence.a_release.notify_waiters();
    })
    .await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_peer_call_admitted_before_the_commit_holds_the_successor_until_the_peer_replies() {
    for_both(|fence| async move {
        let gate = Gate::closed();
        fence.hold_b(&gate);
        let chats_before = fence.b_chat_count();
        let (old_tools, _lease) = fence.tools_for(&fence.manager, "run-old");
        let old_tools = Arc::new(old_tools);
        let call = spawn_create(&old_tools, "held-create");
        wait_until("B to hold the call", || gate.entered() == 1).await;
        assert_eq!(
            fence.held_by(&fence.manager),
            1,
            "A counts the admitted call"
        );

        let hand_off = spawn_hand_off(&old_tools, "hand-off-held");
        settle_briefly().await;
        assert_eq!(
            fence.a_turns_with("Continue as the successor"),
            0,
            "the successor waits for B's reply"
        );
        assert_eq!(
            fence.b_chat_count(),
            chats_before,
            "the effect has not landed"
        );

        gate.open();
        call.await.unwrap().unwrap();
        hand_off.await.unwrap().unwrap();
        wait_until("the successor's first turn", || {
            fence.a_turns_with("Continue as the successor") == 1
        })
        .await;
        assert_eq!(
            fence.b_chat_count(),
            chats_before + 1,
            "the effect landed once"
        );
        assert_eq!(gate.entered(), 1);
        assert_eq!(fence.held_by(&fence.manager), 0);
        fence.a_release.notify_waiters();
    })
    .await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_hand_off_replay_with_a_peer_call_pending_changes_nothing_on_the_peer() {
    for_both(|fence| async move {
        let gate = Gate::closed();
        fence.hold_b(&gate);
        let chats_before = fence.b_chat_count();
        let (old_tools, _lease) = fence.tools_for(&fence.manager, "run-old");
        let old_tools = Arc::new(old_tools);
        let call = spawn_create(&old_tools, "replayed-create");
        wait_until("B to hold the call", || gate.entered() == 1).await;
        let first = spawn_hand_off(&old_tools, "hand-off-replay");
        settle_briefly().await;
        let replay = spawn_hand_off(&old_tools, "hand-off-replay");
        settle_briefly().await;
        assert_eq!(fence.a_turns_with("Continue as the successor"), 0);

        gate.open();
        call.await.unwrap().unwrap();
        let (first, replay) = (
            first.await.unwrap().unwrap(),
            replay.await.unwrap().unwrap(),
        );
        assert_eq!(
            first["chatId"], replay["chatId"],
            "the replay names the same successor"
        );
        wait_until("the successor's first turn", || {
            fence.a_turns_with("Continue as the successor") >= 1
        })
        .await;
        settle_briefly().await;
        assert_eq!(
            fence.a_turns_with("Continue as the successor"),
            1,
            "no second turn"
        );
        assert_eq!(gate.entered(), 1, "B saw the call once");
        assert_eq!(fence.b_chat_count(), chats_before + 1, "one effect on B");
        fence.a_release.notify_waiters();
    })
    .await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_stop_of_the_predecessor_does_not_cancel_an_admitted_peer_call() {
    for_both(|fence| async move {
        let gate = Gate::closed();
        fence.hold_b(&gate);
        let chats_before = fence.b_chat_count();
        let (old_tools, _lease) = fence.tools_for(&fence.manager, "run-old");
        let old_tools = Arc::new(old_tools);
        let call = spawn_create(&old_tools, "stopped-create");
        wait_until("B to hold the call", || gate.entered() == 1).await;

        let admin = mast_rpc::memory_client(fence.a.rpc_service());
        let stop = serde_json::to_value(mast_doc::SessionCommandPayload::Interrupt {}).unwrap();
        admin
            .call(
                methods::QUEUE_COMMAND,
                json!({ "chatId": fence.manager, "command": stop }),
            )
            .await
            .unwrap();
        settle_briefly().await;
        assert_eq!(
            fence.held_by(&fence.manager),
            1,
            "the Stop does not release the count"
        );
        assert_eq!(fence.b_chat_count(), chats_before);

        gate.open();
        call.await.unwrap().unwrap();
        wait_until("the count to clear", || fence.held_by(&fence.manager) == 0).await;
        assert_eq!(
            fence.b_chat_count(),
            chats_before + 1,
            "the call was not cancelled"
        );
    })
    .await;
}

#[tokio::test(flavor = "multi_thread")]
async fn killing_the_calling_connection_mid_call_keeps_the_count_until_the_peer_replies() {
    for_both(|fence| async move {
        let gate = Gate::closed();
        fence.hold_b(&gate);
        let chats_before = fence.b_chat_count();
        let (old_tools, _lease) = fence.tools_for(&fence.manager, "run-old");
        let old_tools = Arc::new(old_tools);
        let call = spawn_create(&old_tools, "killed-create");
        wait_until("B to hold the call", || gate.entered() == 1).await;

        // The calling MCP process dies: its end of the call goes away.
        call.abort();
        let _ = call.await;
        settle_briefly().await;
        assert_eq!(
            fence.held_by(&fence.manager),
            1,
            "the engine's task still owns the count"
        );

        gate.open();
        wait_until("the count to clear", || fence.held_by(&fence.manager) == 0).await;
        assert_eq!(
            fence.b_chat_count(),
            chats_before + 1,
            "the write landed once"
        );
    })
    .await;
}

#[tokio::test(flavor = "multi_thread")]
async fn peer_dispatch_works_through_both_injections_and_is_refused_after_hand_off() {
    for_both(|fence| async move {
        let lease = fence.a.sessions.agent_tokens().mint(&fence.manager, "run-old", SPACE_A, &fence.a.device_id);
        let injection = mast_harness::AgentToolsInjection {
            server_name: "mast-agent".into(),
            command: "mast".into(),
            args: vec!["mcp".into()],
            env: [("MAST_AGENT_TOKEN".to_string(), lease.token().to_owned())].into(),
        };
        // Both harnesses start the same stdio server with the same token.
        let claude = injection.claude_server_config();
        let codex = injection.codex_config_overrides();
        assert_eq!(claude["env"]["MAST_AGENT_TOKEN"], lease.token());
        assert_eq!(codex["mcp_servers.mast-agent.env"]["MAST_AGENT_TOKEN"], lease.token());
        let token = if fence.harness == HarnessId::Codex {
            codex["mcp_servers.mast-agent.env"]["MAST_AGENT_TOKEN"].as_str().unwrap().to_owned()
        } else {
            claude["env"]["MAST_AGENT_TOKEN"].as_str().unwrap().to_owned()
        };
        let tools = Arc::new(Tools::new(Arc::new(Mast::with_client(mast_rpc::memory_client(fence.a.rpc_service()), Some(token)))));
        let schema = tools.list().into_iter().find(|t| t.name == "create_chat").unwrap().input_schema;
        assert!(schema["properties"].get("peer").is_some(), "create_chat exposes `peer`");

        let created = tools.call("create_chat", create_on_b("dispatch-create")).await.unwrap();
        let worker = created["chatId"].as_str().unwrap().to_owned();
        let on_b = |chat: &str| fence.b.workspace.read_chats().unwrap().iter().any(|c| c.id == chat);
        assert!(on_b(&worker));
        tools.call("send_message", json!({ "peer": PEER, "chat": worker, "text": "more" })).await.unwrap();
        tools.call("interrupt_chat", json!({ "peer": PEER, "chat": worker })).await.unwrap();
        tools.call("report_to_parent", json!({ "peer": PEER, "text": "STATUS: progress" })).await.ok();
        tools.call("respond_to_input", json!({ "peer": PEER, "chat": worker, "request_id": "none", "answers": [] })).await.ok();
        tools.call("archive_chat", json!({ "peer": PEER, "chat": worker })).await.unwrap();
        let pushed_repo = fence.a_data.parent().unwrap().join("project");
        git(&pushed_repo, &["checkout", "-q", "-b", "feature/x"]);
        std::fs::write(pushed_repo.join("f.txt"), "f\n").unwrap();
        git(&pushed_repo, &["add", "."]);
        git(&pushed_repo, &["commit", "-q", "-m", "f"]);
        tools.call("peer_push_branch", json!({ "peer": PEER, "repo": pushed_repo, "branch": "feature/x", "project": SPACE_B, "base": "main" })).await.unwrap();

        // The same calls with the handed-off chat's token are refused.
        fence.hand_off(&tools, "hand-off-dispatch", "Continue as the successor").await.unwrap();
        wait_until("the successor's first turn", || fence.a_turns_with("Continue as the successor") == 1).await;
        let chats_before = fence.b_chat_count();
        assert!(tools.call("create_chat", create_on_b("dispatch-late")).await.is_err());
        assert!(tools.call("send_message", json!({ "peer": PEER, "chat": worker, "text": "late" })).await.is_err());
        assert!(tools.call("archive_chat", json!({ "peer": PEER, "chat": worker })).await.is_err());
        assert_eq!(fence.b_chat_count(), chats_before);
        fence.a_release.notify_waiters();
    })
    .await;
}
