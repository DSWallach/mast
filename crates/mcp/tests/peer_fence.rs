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
use mast_engine::peer_ledger::{Admit, KeyState, PairingState};
use mast_engine::peer_link::{
    CLIENT_ENGINE_LINK, CLIENT_MCP, PAIRING_PREFIX, PEER_PAIR_METHOD, PeerRegistry,
};
use mast_engine::peer_outbound::{Links, SavedPeer, save_links};
use mast_engine::{EngineCore, HarnessRegistry};
use mast_harness::{Harness, HarnessError, RunControls};
use mast_mcp::{Mast, Tools};
use mast_proto::peer_link::PEER_KEYED_CALL;
use mast_proto::{
    AgentEvent, DoneStatus, HarnessId, Model, ReasoningLevel, RunRequest, SteeringMode,
};
use mast_rpc::{RpcError, RpcReply, RpcService, methods};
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

/// A loopback relay between A and B. Cutting it drops every open connection; taking
/// it down also refuses new ones, which is what an unreachable peer looks like.
struct Proxy {
    port: u16,
    upstream: Arc<Mutex<u16>>,
    accept: Option<tokio::task::JoinHandle<()>>,
    conns: Arc<Mutex<Vec<tokio::task::JoinHandle<()>>>>,
}

impl Proxy {
    async fn start(upstream: u16) -> Proxy {
        let listener = tokio::net::TcpListener::bind(("127.0.0.1", 0))
            .await
            .unwrap();
        let port = listener.local_addr().unwrap().port();
        let mut proxy = Proxy {
            port,
            upstream: Arc::new(Mutex::new(upstream)),
            accept: None,
            conns: Arc::default(),
        };
        proxy.accept = Some(proxy.spawn_accept(listener));
        proxy
    }

    fn spawn_accept(&self, listener: tokio::net::TcpListener) -> tokio::task::JoinHandle<()> {
        let (upstream, conns) = (self.upstream.clone(), self.conns.clone());
        tokio::spawn(async move {
            while let Ok((mut inbound, _)) = listener.accept().await {
                let port = *upstream.lock().unwrap();
                let conn = tokio::spawn(async move {
                    if let Ok(mut outbound) =
                        tokio::net::TcpStream::connect(("127.0.0.1", port)).await
                    {
                        let _ = tokio::io::copy_bidirectional(&mut inbound, &mut outbound).await;
                    }
                });
                conns.lock().unwrap().push(conn);
            }
        })
    }

    fn url(&self) -> String {
        format!("ws://127.0.0.1:{}", self.port)
    }

    /// Drop every open connection; new ones are still accepted.
    fn cut(&self) {
        for conn in self.conns.lock().unwrap().drain(..) {
            conn.abort();
        }
    }

    /// Drop every connection and refuse new ones.
    async fn down(&mut self) {
        if let Some(accept) = self.accept.take() {
            accept.abort();
            let _ = accept.await;
        }
        self.cut();
    }

    /// Relay new connections to `upstream` from now on, dropping the open ones.
    fn repoint(&self, upstream: u16) {
        *self.upstream.lock().unwrap() = upstream;
        self.cut();
    }

    /// Accept again on the same port, relaying to `upstream`.
    async fn up(&mut self, upstream: u16) {
        *self.upstream.lock().unwrap() = upstream;
        let listener = tokio::net::TcpListener::bind(("127.0.0.1", self.port))
            .await
            .unwrap();
        self.accept = Some(self.spawn_accept(listener));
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
    /// What A's saved link dials: a loopback relay in front of B that a test can cut.
    proxy: Proxy,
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
        let b_port = listener.local_addr().unwrap().port();
        let url = format!("ws://127.0.0.1:{b_port}");
        let proxy = Proxy::start(b_port).await;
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
            proxy,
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
                    url: self.proxy.url(),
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
    fn tools_for(&self, chat: &str, run: &str) -> (Tools, impl Sized + use<>) {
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

/// One write only: a prompt or title would add a second write after the first, which a hand-off
/// in between rightly refuses.
fn create_on_b(key: &str) -> Value {
    json!({ "peer": PEER, "project": SPACE_B, "harness": "claude-code", "idempotencyKey": key })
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

fn store(fence: &Fence) -> Arc<mast_engine::peer_call::PeerCallStore> {
    fence
        .a
        .sessions
        .agent_tokens()
        .peer_call_store_for_test()
        .expect("A opened its peer call store at startup")
}

/// Fast asks, so a test sees several of them in well under a second.
fn fast_asks(fence: &Fence, call_timeout: Duration) {
    store(fence).set_timing_for_test(
        call_timeout,
        Duration::from_millis(50),
        Duration::from_millis(100),
    );
}

fn b_port(fence: &Fence) -> u16 {
    fence.url.rsplit(':').next().unwrap().parse().unwrap()
}

fn pairing_id(fence: &Fence) -> String {
    fence.registry.list()[0].id.clone()
}

fn key_state(fence: &Fence, pairing: &str, key: &str) -> Option<KeyState> {
    fence.registry.ledger().unwrap().key_state(pairing, key)
}

/// A restarted engine A: the old one shut down, a new one assembled on the same data
/// folder, so it resumes whatever `peer-calls.json` holds. `records`, when given, is
/// written to that file first, as a crash between the record and the send would leave it.
async fn restarted(mut fence: Fence, records: Option<Value>) -> Fence {
    let root = fence
        .a_data
        .parent()
        .unwrap()
        .parent()
        .unwrap()
        .to_path_buf();
    fence.a.shutdown().await;
    if let Some(records) = records {
        std::fs::write(
            fence.a_data.join("peer-calls.json"),
            serde_json::to_vec(&records).unwrap(),
        )
        .unwrap();
    }
    // The old engine holds the data folder's lock until it is dropped, so it goes before the new
    // one is assembled; a throwaway engine on another folder stands in meanwhile.
    let old = std::mem::replace(
        &mut fence.a,
        engine(
            &root,
            "a-placeholder",
            fence.harness,
            fence.a_prompts.clone(),
            fence.a_release.clone(),
        ),
    );
    drop(old);
    fence.a = engine(
        &root,
        "a",
        fence.harness,
        fence.a_prompts.clone(),
        fence.a_release.clone(),
    );
    fence
}

fn record_for(fence: &Fence, key: &str) -> Value {
    json!({ "records": [{ "key": key, "peer": PEER, "method": "Mutate", "chat": fence.manager, "startedAt": 0 }] })
}

/// A write whose answer never reaches A: it is held at B and A stops hearing about it
/// (`cut`), or A's own timeout is short. The successor must stay held, the peer must
/// still be running the call, and everything resolves once B finishes it.
async fn unknown_outcome_holds_the_successor(fence: Fence, call_timeout: Duration, cut: bool) {
    let store = store(&fence);
    fast_asks(&fence, call_timeout);
    let gate = Gate::closed();
    fence.hold_b(&gate);
    let chats_before = fence.b_chat_count();
    let pairing = pairing_id(&fence);
    let (old_tools, _lease) = fence.tools_for(&fence.manager, "run-old");
    let old_tools = Arc::new(old_tools);
    let call = spawn_create(&old_tools, "unknown-create");
    wait_until("B to hold the call", || gate.entered() == 1).await;
    if cut {
        fence.proxy.cut();
    }
    let unknown = call.await.unwrap().unwrap_err();
    assert!(unknown.contains("may or may not have landed"), "{unknown}");
    let record = store.records().pop().expect("the record stays");
    assert_eq!(fence.held_by(&fence.manager), 1);

    let hand_off = spawn_hand_off(&old_tools, "hand-off-unknown");
    settle_briefly().await;
    settle_briefly().await;
    assert_eq!(fence.a_turns_with("Continue as the successor"), 0);
    assert_eq!(
        key_state(&fence, &pairing, &record.key),
        Some(KeyState::Running),
        "B still runs the call: asking about it never tombstones it"
    );
    assert_eq!(fence.held_by(&fence.manager), 1);
    assert_eq!(fence.b_chat_count(), chats_before);

    gate.open();
    hand_off.await.unwrap().unwrap();
    wait_until("the record to clear", || store.records().is_empty()).await;
    wait_until("the successor's first turn", || {
        fence.a_turns_with("Continue as the successor") == 1
    })
    .await;
    assert_eq!(
        fence.b_chat_count(),
        chats_before + 1,
        "the write landed once"
    );
    assert_eq!(gate.entered(), 1);
    fence.a_release.notify_waiters();
}

#[tokio::test(flavor = "multi_thread")]
async fn a_link_cut_after_the_send_gets_pending_while_the_peer_still_runs_it_and_no_tombstone() {
    for_both(|fence| unknown_outcome_holds_the_successor(fence, Duration::from_secs(30), true))
        .await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_call_timeout_starts_asking_and_never_releases_the_successor() {
    for_both(|fence| unknown_outcome_holds_the_successor(fence, Duration::from_millis(300), false))
        .await;
}

fn copy_data_without_lock(from: &Path, to: &Path) {
    std::fs::create_dir_all(to).unwrap();
    for entry in std::fs::read_dir(from).unwrap() {
        let entry = entry.unwrap();
        if entry.file_name() == "peer-ledger.lock" {
            continue;
        }
        let target = to.join(entry.file_name());
        if entry.file_type().unwrap().is_dir() {
            copy_data_without_lock(&entry.path(), &target);
        } else {
            std::fs::copy(entry.path(), target).unwrap();
        }
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn a_peer_restart_while_a_call_was_running_answers_settled_and_nothing_lands_later() {
    for_both(|fence| async move {
        let store = store(&fence);
        fast_asks(&fence, Duration::from_secs(30));
        let gate = Gate::closed();
        fence.hold_b(&gate);
        let chats_before = fence.b_chat_count();
        let pairing = pairing_id(&fence);
        let (old_tools, _lease) = fence.tools_for(&fence.manager, "run-old");
        let old_tools = Arc::new(old_tools);
        let call = spawn_create(&old_tools, "peer-restart-create");
        wait_until("B to hold the call", || gate.entered() == 1).await;
        let key = store.records()[0].key.clone();
        assert_eq!(key_state(&fence, &pairing, &key), Some(KeyState::Running));
        fence.proxy.cut();
        call.await.unwrap().unwrap_err();

        // B's process restarts: a new ledger on a copy of its data folder, its lock
        // file left behind, listening on a new port that A's link is moved to.
        let b_data = fence
            .a_data
            .parent()
            .unwrap()
            .parent()
            .unwrap()
            .join("b")
            .join("data");
        let b2_data = fence
            .a_data
            .parent()
            .unwrap()
            .parent()
            .unwrap()
            .join("b2")
            .join("data");
        copy_data_without_lock(&b_data, &b2_data);
        let registry2 = PeerRegistry::open(&b2_data).unwrap();
        registry2.start_ledger().unwrap();
        assert_eq!(
            registry2.ledger().unwrap().key_state(&pairing, &key),
            Some(KeyState::Settled),
            "startup settles a running key before any connection is accepted"
        );
        let listener = tokio::net::TcpListener::bind(("127.0.0.1", 0))
            .await
            .unwrap();
        let port = listener.local_addr().unwrap().port();
        let _serving = tokio::spawn(mast_rpc::serve_ws_listener_authed(
            listener,
            registry2.authenticator(fence.b.rpc_service()),
        ));
        fence.proxy.repoint(port);

        wait_until("the settled answer to clear the record", || {
            store.records().is_empty()
        })
        .await;
        settle_briefly().await;
        assert_eq!(fence.b_chat_count(), chats_before, "the write never lands");
        assert_eq!(fence.held_by(&fence.manager), 0);
        fence.a_release.notify_waiters();
    })
    .await;
}

#[tokio::test(flavor = "multi_thread")]
async fn an_unseen_call_is_tombstoned_and_a_late_arrival_is_refused() {
    for_both(|fence| async move {
        let chats_before = fence.b_chat_count();
        let pairing = pairing_id(&fence);
        let records = record_for(&fence, "never-arrived");
        let fence = restarted(fence, Some(records)).await;
        let store = store(&fence);
        wait_until("the resumed ask to clear the record", || store.records().is_empty()).await;
        assert_eq!(
            key_state(&fence, &pairing, "never-arrived"),
            Some(KeyState::Tombstoned),
            "B tombstoned the key it never saw"
        );

        // The call itself arrives late, over the engine's own link: B refuses it.
        let link = mast_rpc::connect_ws_peer(&fence.url, Some(&fence.token), Some(CLIENT_ENGINE_LINK))
            .await
            .unwrap();
        let late = link
            .call(
                PEER_KEYED_CALL,
                json!({ "key": "never-arrived", "method": "Mutate", "params": raw_create_chat(&fence, "late-chat") }),
            )
            .await;
        assert!(late.is_err(), "a tombstoned key never runs");
        assert_eq!(fence.b_chat_count(), chats_before);
    })
    .await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_pending_record_for_a_revoked_pairing_is_cleared_as_refused() {
    for_both(|fence| async move {
        let chats_before = fence.b_chat_count();
        let records = record_for(&fence, "revoked-unseen");
        assert_eq!(fence.registry.revoke("mac").unwrap(), 1);
        let fence = restarted(fence, Some(records)).await;
        let store = store(&fence);
        wait_until("the revoked answer to clear the record", || {
            store.records().is_empty()
        })
        .await;
        assert_eq!(fence.b_chat_count(), chats_before);
        assert_eq!(fence.held_by(&fence.manager), 0);
    })
    .await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_restart_with_a_peer_call_pending_holds_the_successor_until_the_peer_answers() {
    for_both(|fence| async move {
        let gate = Gate::closed();
        fence.hold_b(&gate);
        let chats_before = fence.b_chat_count();
        let (old_tools, _lease) = fence.tools_for(&fence.manager, "run-old");
        let old_tools = Arc::new(old_tools);
        let call = spawn_create(&old_tools, "restart-create");
        wait_until("B to hold the call", || gate.entered() == 1).await;
        fence.proxy.cut();
        call.await.unwrap().unwrap_err();

        let fence = restarted(fence, None).await;
        let store = store(&fence);
        assert_eq!(store.records().len(), 1, "the record survives the restart");
        assert_eq!(fence.held_by(&fence.manager), 1);

        let (tools, _lease) = fence.tools_for(&fence.manager, "run-restarted");
        let tools = Arc::new(tools);
        let hand_off = spawn_hand_off(&tools, "hand-off-restart");
        settle_briefly().await;
        assert_eq!(fence.a_turns_with("Continue as the successor"), 0);
        assert_eq!(fence.held_by(&fence.manager), 1);

        gate.open();
        hand_off.await.unwrap().unwrap();
        wait_until("the record to clear", || store.records().is_empty()).await;
        wait_until("the successor's first turn", || {
            fence.a_turns_with("Continue as the successor") == 1
        })
        .await;
        assert_eq!(
            fence.b_chat_count(),
            chats_before + 1,
            "the call landed once"
        );
        assert_eq!(gate.entered(), 1, "it was never sent again");
        fence.a_release.notify_waiters();
    })
    .await;
}

#[tokio::test(flavor = "multi_thread")]
async fn an_unreachable_peer_keeps_the_successor_held_and_the_required_action_never_releases_it() {
    for_both(|mut fence| async move {
        let store = store(&fence);
        fast_asks(&fence, Duration::from_secs(30));
        let gate = Gate::closed();
        fence.hold_b(&gate);
        let chats_before = fence.b_chat_count();
        let (old_tools, _lease) = fence.tools_for(&fence.manager, "run-old");
        let old_tools = Arc::new(old_tools);
        let call = spawn_create(&old_tools, "unreachable-create");
        wait_until("B to hold the call", || gate.entered() == 1).await;
        let hand_off = spawn_hand_off(&old_tools, "hand-off-unreachable");
        settle_briefly().await;
        fence.proxy.down().await;
        call.await.unwrap().unwrap_err();

        wait_until("the Required Action", || {
            let outline = mast_doc::materialize_work_outline(
                SPACE_A,
                &fence.a.workspace.work_outline_inputs(SPACE_A),
            );
            serde_json::to_string(&outline)
                .unwrap()
                .contains("Ask again now")
        })
        .await;
        store.ask_again_now();
        settle_briefly().await;
        assert_eq!(fence.a_turns_with("Continue as the successor"), 0);
        assert_eq!(
            fence.held_by(&fence.manager),
            1,
            "asking again releases nothing"
        );

        let port = b_port(&fence);
        fence.proxy.up(port).await;
        gate.open();
        hand_off.await.unwrap().unwrap();
        wait_until("the record to clear", || store.records().is_empty()).await;
        wait_until("the successor's first turn", || {
            fence.a_turns_with("Continue as the successor") == 1
        })
        .await;
        assert_eq!(fence.b_chat_count(), chats_before + 1);
        fence.a_release.notify_waiters();
    })
    .await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_revoked_pairing_drains_its_running_call_and_then_clears_the_record() {
    for_both(|fence| async move {
        let store = store(&fence);
        fast_asks(&fence, Duration::from_secs(30));
        let gate = Gate::closed();
        fence.hold_b(&gate);
        let chats_before = fence.b_chat_count();
        let pairing = pairing_id(&fence);
        let (old_tools, _lease) = fence.tools_for(&fence.manager, "run-old");
        let old_tools = Arc::new(old_tools);
        let call = spawn_create(&old_tools, "revoked-create");
        wait_until("B to hold the call", || gate.entered() == 1).await;
        fence.proxy.cut();
        call.await.unwrap().unwrap_err();

        assert_eq!(fence.registry.revoke("mac").unwrap(), 1);
        let ledger = fence.registry.ledger().unwrap();
        assert_eq!(ledger.pairing_state(&pairing), Some(PairingState::Revoking));
        let hand_off = spawn_hand_off(&old_tools, "hand-off-revoked");
        settle_briefly().await;
        assert_eq!(
            store.records().len(),
            1,
            "the draining write is still pending"
        );
        assert_eq!(fence.a_turns_with("Continue as the successor"), 0);

        gate.open();
        let successor = hand_off.await.unwrap().unwrap()["chatId"]
            .as_str()
            .unwrap()
            .to_owned();
        wait_until("the record to clear", || store.records().is_empty()).await;
        wait_until("the pairing to finish draining", || {
            ledger.pairing_state(&pairing) == Some(PairingState::Revoked)
        })
        .await;
        assert_eq!(
            fence.b_chat_count(),
            chats_before,
            "the drained write is refused: the revocation took the pairing's reach away"
        );

        let (tools, _lease) = fence.tools_for(&successor, "run-new");
        assert!(
            tools
                .call("create_chat", create_on_b("after-revoke"))
                .await
                .is_err()
        );
        assert_eq!(fence.b_chat_count(), chats_before);
        fence.a_release.notify_waiters();
    })
    .await;
}

/// An engine that predates keyed calls: it answers `EngineInfo` without the
/// capability and the keyed method as unknown, and counts how often it was sent one.
struct OldPeer {
    keyed: Arc<AtomicUsize>,
}

#[async_trait]
impl RpcService for OldPeer {
    async fn handle(&self, method: &str, _params: Value) -> Result<RpcReply, RpcError> {
        match method {
            methods::ENGINE_INFO => Ok(RpcReply::Value(
                json!({ "deviceId": "old-device", "workspaceScope": "local" }),
            )),
            methods::LIST_HARNESSES => Ok(RpcReply::Value(json!([]))),
            PEER_KEYED_CALL => {
                self.keyed.fetch_add(1, SeqCst);
                Err(RpcError::UnknownMethod(method.into()))
            }
            _ => Err(RpcError::UnknownMethod(method.into())),
        }
    }
}

const OLD_PEER: &str = "oldy";

/// The old peer saved next to `fedora` on A, and the count of keyed calls it was sent.
async fn save_old_peer(fence: &Fence) -> (Arc<AtomicUsize>, tokio::task::JoinHandle<()>) {
    let keyed = Arc::new(AtomicUsize::new(0));
    let listener = tokio::net::TcpListener::bind(("127.0.0.1", 0))
        .await
        .unwrap();
    let url = format!("ws://127.0.0.1:{}", listener.local_addr().unwrap().port());
    let serving = tokio::spawn(mast_rpc::serve_ws_listener(
        listener,
        Arc::new(OldPeer {
            keyed: keyed.clone(),
        }),
    ));
    save_links(
        &fence.a_data,
        &Links {
            peers: vec![
                SavedPeer {
                    name: PEER.into(),
                    url: fence.proxy.url(),
                    token: fence.token.clone(),
                },
                SavedPeer {
                    name: OLD_PEER.into(),
                    url,
                    token: "unused".into(),
                },
            ],
        },
    )
    .unwrap();
    (keyed, serving)
}

/// The agent's own `peer_call` write, as the engine tool sees it.
async fn peer_write(fence: &Fence, peer: &str, params: Value) -> Result<Value, String> {
    let lease = fence.a.sessions.agent_tokens().mint(
        &fence.manager,
        "run-write",
        SPACE_A,
        &fence.a.device_id,
    );
    let mast = Mast::with_client(
        mast_rpc::memory_client(fence.a.rpc_service()),
        Some(lease.token().to_owned()),
    );
    mast.agent_tool(
        mast_proto::agent_tools::tools::PEER_CALL,
        json!({ "peer": peer, "method": "Mutate", "params": params, "snapshot": false }),
    )
    .await
    .map_err(|e| format!("{e:#}"))
}

#[tokio::test(flavor = "multi_thread")]
async fn a_peer_without_keyed_call_support_serves_reads_and_refuses_agent_writes_with_an_upgrade_message()
 {
    for_both(|fence| async move {
        let (keyed, _serving) = save_old_peer(&fence).await;
        let read = fence.a.sessions.agent_tokens().mint(
            &fence.manager,
            "run-read",
            SPACE_A,
            &fence.a.device_id,
        );
        let mast = Mast::with_client(
            mast_rpc::memory_client(fence.a.rpc_service()),
            Some(read.token().to_owned()),
        );
        mast.agent_tool(
            mast_proto::agent_tools::tools::PEER_CALL,
            json!({ "peer": OLD_PEER, "method": "ListHarnesses", "params": {}, "snapshot": true }),
        )
        .await
        .expect("a read still works");

        let refused = peer_write(&fence, OLD_PEER, raw_create_chat(&fence, "old-chat"))
            .await
            .unwrap_err();
        assert!(
            refused.contains(&format!("Update Mast on {OLD_PEER}")),
            "{refused}"
        );
        assert_eq!(keyed.load(SeqCst), 0, "no bare or keyed write was sent");
        assert!(store(&fence).records().is_empty());
        assert_eq!(fence.held_by(&fence.manager), 0);
    })
    .await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_stale_capability_on_an_old_peer_applies_nothing_and_clears_the_record_as_refused() {
    for_both(|fence| async move {
        let (keyed, _serving) = save_old_peer(&fence).await;
        let store = store(&fence);
        store.set_capability_for_test(OLD_PEER, true);

        let refused = peer_write(&fence, OLD_PEER, raw_create_chat(&fence, "stale-cap"))
            .await
            .unwrap_err();
        assert!(
            refused.contains(&format!("Update Mast on {OLD_PEER}")),
            "{refused}"
        );
        assert_eq!(
            keyed.load(SeqCst),
            1,
            "the keyed call reached the old peer once"
        );
        assert!(
            store.records().is_empty(),
            "method-not-found clears the record as refused"
        );
        assert_eq!(fence.held_by(&fence.manager), 0);

        // The capability was forgotten: the next write is refused before it is sent.
        let again = peer_write(&fence, OLD_PEER, raw_create_chat(&fence, "stale-cap-2"))
            .await
            .unwrap_err();
        assert!(again.contains("Update Mast on"), "{again}");
        assert_eq!(keyed.load(SeqCst), 1, "nothing more was sent");
    })
    .await;
}

#[tokio::test(flavor = "multi_thread")]
async fn an_old_connection_cannot_write_after_a_revocation_and_running_keys_drain_first() {
    for_both(|fence| async move {
        let chats_before = fence.b_chat_count();
        let link = Arc::new(
            mast_rpc::connect_ws_peer(&fence.url, Some(&fence.token), Some(CLIENT_ENGINE_LINK))
                .await
                .unwrap(),
        );
        let gate = Gate::closed();
        fence.hold_b(&gate);
        let pairing = pairing_id(&fence);
        let running = {
            let link = link.clone();
            let call = json!({ "key": "running-key", "method": "Mutate", "params": raw_create_chat(&fence, "drained") });
            tokio::spawn(async move { link.call(PEER_KEYED_CALL, call).await })
        };
        wait_until("B to hold the call", || gate.entered() == 1).await;
        assert_eq!(fence.registry.revoke("mac").unwrap(), 1);
        let ledger = fence.registry.ledger().unwrap();
        assert_eq!(ledger.pairing_state(&pairing), Some(PairingState::Revoking));

        // The connection opened before the revocation is refused a new key while the running one drains.
        let raced = link
            .call(
                PEER_KEYED_CALL,
                json!({ "key": "raced-key", "method": "Mutate", "params": raw_create_chat(&fence, "raced") }),
            )
            .await;
        assert!(raced.is_err(), "a key arriving after the revocation is refused");
        assert_eq!(key_state(&fence, &pairing, "raced-key"), None);

        gate.open();
        let _ = running.await.unwrap();
        wait_until("the pairing to finish draining", || {
            ledger.pairing_state(&pairing) == Some(PairingState::Revoked)
        })
        .await;
        // The revocation took the pairing's reach away, so the drained write is refused on B
        // rather than landing; its key still ends `applied` (with that refusal as its answer).
        assert_eq!(fence.b_chat_count(), chats_before, "no effect lands after the revocation");
        assert_eq!(key_state(&fence, &pairing, "running-key"), Some(KeyState::Applied));
    })
    .await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_revoked_pairing_is_never_pruned_and_never_admits_a_call_again() {
    for_both(|fence| async move {
        let pairing = pairing_id(&fence);
        let token_hash = fence.registry.list()[0].token_hash.clone();
        let ledger = fence.registry.ledger().unwrap();
        assert!(matches!(
            ledger.admit(&pairing, &token_hash, true, "k1"),
            Admit::Run
        ));
        ledger.complete(&pairing, "k1", Ok(json!({})));
        assert_eq!(fence.registry.revoke("mac").unwrap(), 1);
        assert_eq!(ledger.pairing_state(&pairing), Some(PairingState::Revoked));

        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_millis() as i64;
        ledger.prune(now + 8 * 24 * 60 * 60 * 1000);
        assert_eq!(
            ledger.pairing_state(&pairing),
            Some(PairingState::Revoked),
            "a revoked pairing is kept past the retention window"
        );
        assert!(matches!(
            ledger.admit(&pairing, &token_hash, true, "k2"),
            Admit::Refused(_)
        ));
        assert_eq!(key_state(&fence, &pairing, "k2"), None);
    })
    .await;
}

#[tokio::test(flavor = "multi_thread")]
async fn re_pairing_after_a_revocation_creates_a_new_scope_with_fresh_keys() {
    for_both(|fence| async move {
        let old = pairing_id(&fence);
        let old_hash = fence.registry.list()[0].token_hash.clone();
        let ledger = fence.registry.ledger().unwrap();
        assert!(matches!(
            ledger.admit(&old, &old_hash, true, "same-key"),
            Admit::Run
        ));
        ledger.complete(&old, "same-key", Ok(json!({})));
        assert_eq!(fence.registry.revoke("mac").unwrap(), 1);

        let code = fence.registry.open_pairing().unwrap();
        let pairing =
            mast_rpc::connect_ws_bearer(&fence.url, Some(&format!("{PAIRING_PREFIX}{code}")))
                .await
                .unwrap();
        pairing
            .call(PEER_PAIR_METHOD, json!({ "label": "mac" }))
            .await
            .unwrap();
        let fresh = pairing_id(&fence);
        let fresh_hash = fence.registry.list()[0].token_hash.clone();
        assert_ne!(fresh, old, "re-pairing is a new scope");
        assert_eq!(
            key_state(&fence, &fresh, "same-key"),
            None,
            "the old keys do not carry over"
        );
        assert!(matches!(
            ledger.admit(&fresh, &fresh_hash, true, "same-key"),
            Admit::Run
        ));
        assert_eq!(ledger.pairing_state(&old), Some(PairingState::Revoked));
    })
    .await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_second_peer_engine_on_the_same_data_folder_is_refused() {
    for_both(|fence| async move {
        let b_data = fence
            .a_data
            .parent()
            .unwrap()
            .parent()
            .unwrap()
            .join("b")
            .join("data");
        let second = PeerRegistry::open(&b_data).unwrap();
        assert!(
            second.start_ledger().is_err(),
            "one engine per data folder holds the ledger"
        );
    })
    .await;
}
