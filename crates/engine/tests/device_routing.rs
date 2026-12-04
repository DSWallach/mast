//! M4b integration: `targetDeviceId` routing — engine A forwards device-addressed RPCs
//! to engine B through B's device-room relay (host relay on B, link cache on A), with a
//! minimal in-memory device-room standing in for the edge DO (route client→host with
//! `from` stamped, host→client by `to`).

#![allow(clippy::disallowed_methods)] // spawn sites here are tests/build scripts (post-mortem P3)
// tungstenite's `accept_hdr_async` callback signature fixes the Err type as a full
// `Response` — its size is not ours to shrink.
#![allow(clippy::result_large_err)]

use std::collections::HashMap;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use async_trait::async_trait;
use base64::Engine as _;
use base64::engine::general_purpose::STANDARD as BASE64;
use futures::stream::BoxStream;
use futures::{SinkExt, StreamExt};
use tokio::net::TcpListener;
use tokio::sync::mpsc;
use tokio_tungstenite::tungstenite::Message as WsMessage;
use tokio_tungstenite::tungstenite::handshake::server::{
    Request as WsRequest, Response as WsResponse,
};

use mast_doc::SessionCommandPayload;
use mast_engine::{
    BranchHeadContext, ChangeRequestError, CheckoutChangeRequestLookup, CheckoutChangeRequests,
    CheckoutSourceContext, EngineCore, HarnessRegistry, Repos,
};
use mast_harness::{Harness, HarnessError, RunControls};
use mast_proto::{
    AgentEvent, ChangeRequestState, ChangeRequestSummary, DoneStatus, HarnessId, Model,
    ReasoningLevel, RunRequest, SandboxLevel, SteeringMode,
};
use mast_rpc::{
    DeviceFrameHeader, HostRelay, HostRelayConfig, LinkCache, LinkCacheConfig, RpcError, RpcReply,
    RpcService, StaticToken, decode_device_frame, encode_device_frame, methods,
};

// ---------------------------------------------------------------------------
// Minimal in-memory device room (route-only subset of the DO semantics)
// ---------------------------------------------------------------------------

#[derive(Default)]
struct RelayState {
    host: Option<mpsc::UnboundedSender<Vec<u8>>>,
    clients: HashMap<String, mpsc::UnboundedSender<Vec<u8>>>,
}

async fn fake_device_room() -> (String, tokio::task::JoinHandle<()>) {
    let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind relay");
    let url = format!(
        "http://127.0.0.1:{}",
        listener.local_addr().expect("addr").port()
    );
    let state = Arc::new(Mutex::new(RelayState::default()));
    let task = tokio::spawn(async move {
        loop {
            let Ok((stream, _)) = listener.accept().await else {
                break;
            };
            let state = state.clone();
            tokio::spawn(async move {
                let mut uri = String::new();
                let Ok(ws) = tokio_tungstenite::accept_hdr_async(
                    stream,
                    |req: &WsRequest, res: WsResponse| {
                        uri = req.uri().to_string();
                        Ok(res)
                    },
                )
                .await
                else {
                    return;
                };
                let query = uri.split_once('?').map(|(_, q)| q).unwrap_or("");
                let is_host = query.contains("role=host");
                let conn_id = query
                    .split('&')
                    .find_map(|kv| kv.strip_prefix("connId="))
                    .unwrap_or("anon")
                    .to_string();
                let (mut sink, mut ws_stream) = ws.split();
                let (tx, mut rx) = mpsc::unbounded_channel::<Vec<u8>>();
                {
                    let mut st = state.lock().expect("lock");
                    if is_host {
                        st.host = Some(tx);
                    } else {
                        st.clients.insert(conn_id.clone(), tx);
                    }
                }
                let writer = tokio::spawn(async move {
                    while let Some(bytes) = rx.recv().await {
                        if sink.send(WsMessage::Binary(bytes)).await.is_err() {
                            break;
                        }
                    }
                });
                while let Some(Ok(message)) = ws_stream.next().await {
                    let WsMessage::Binary(bytes) = message else {
                        continue;
                    };
                    let Ok((header, payload)) = decode_device_frame(&bytes) else {
                        break;
                    };
                    let st = state.lock().expect("lock");
                    if is_host {
                        let Some(to) = header.to else { continue };
                        if let Some(client) = st.clients.get(&to) {
                            let stripped = DeviceFrameHeader::new(header.s, header.k);
                            let _ = client
                                .send(encode_device_frame(&stripped, &payload).expect("encode"));
                        }
                    } else if let Some(host) = &st.host {
                        let mut routed = DeviceFrameHeader::new(header.s, header.k);
                        routed.from = Some(conn_id.clone());
                        let _ = host.send(encode_device_frame(&routed, &payload).expect("encode"));
                    }
                }
                writer.abort();
            });
        }
    });
    (url, task)
}

// ---------------------------------------------------------------------------
// Engine fixtures
// ---------------------------------------------------------------------------

/// Instant mock harness so a forwarded QueueCommand fully executes on the target.
struct InstantHarness;

#[async_trait]
impl Harness for InstantHarness {
    fn id(&self) -> HarnessId {
        HarnessId::Mock
    }
    fn display_name(&self) -> &str {
        "Instant"
    }
    fn supports_steering(&self) -> bool {
        false
    }
    fn steering_mode(&self) -> SteeringMode {
        SteeringMode::TurnBoundary
    }
    fn reasoning_levels(&self) -> &[ReasoningLevel] {
        &[]
    }
    /// A Manager's role instructions are always delivered, so a role hand-off
    /// to this host needs a harness that can take them.
    fn instruction_support(&self) -> mast_harness::InstructionSupport {
        mast_harness::InstructionSupport::Supported {
            channel: mast_harness::InstructionChannel::Test,
            replace_strategy: mast_harness::InstructionReplaceStrategy::RespawnResume,
            max_bytes: 64 * 1024,
        }
    }
    async fn models(&self) -> Result<Vec<Model>, HarnessError> {
        Ok(vec![])
    }
    async fn run(
        &self,
        _request: RunRequest,
        _controls: RunControls,
    ) -> Result<BoxStream<'static, Result<AgentEvent, HarnessError>>, HarnessError> {
        Ok(futures::stream::iter([
            Ok(AgentEvent::SessionStarted {
                harness: HarnessId::Mock,
                model: "instant-1".into(),
                tools: vec![],
                cwd: "/tmp".into(),
                session_id: "hs-1".into(),
                assistant_message_id: "a-1".into(),
                chat_id: None,
                space_id: None,
            }),
            Ok(AgentEvent::TextDelta {
                text: "remote reply".into(),
            }),
            Ok(AgentEvent::Done {
                status: DoneStatus::Completed,
                result: None,
                error: None,
                session_id: Some("hs-1".into()),
            }),
        ])
        .boxed())
    }
}

fn registry() -> Arc<HarnessRegistry> {
    let registry = HarnessRegistry::new();
    registry.register(Arc::new(InstantHarness));
    Arc::new(registry)
}

fn assemble(dir: &std::path::Path, device_id: &str) -> EngineCore {
    std::fs::create_dir_all(dir).expect("create data dir");
    std::fs::write(dir.join("device-id"), device_id).expect("write device id");
    let mut core = EngineCore::assemble(dir, registry(), HarnessId::Mock, None)
        .expect("engine assembles");
    core.repos = Repos::with_worktrees_root(dir, device_id, dir.join("worktrees"));
    core
}

async fn git(cwd: &std::path::Path, args: &[&str]) {
    let output = tokio::process::Command::new("git")
        .args(args)
        .current_dir(cwd)
        .env("GIT_AUTHOR_NAME", "test")
        .env("GIT_AUTHOR_EMAIL", "test@test")
        .env("GIT_COMMITTER_NAME", "test")
        .env("GIT_COMMITTER_EMAIL", "test@test")
        .output()
        .await
        .expect("git spawns");
    assert!(
        output.status.success(),
        "git {args:?} failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
}

async fn init_workspace_repo(path: &std::path::Path) {
    std::fs::create_dir_all(path.join("src")).expect("repo tree");
    git(path, &["init", "-b", "main"]).await;
    std::fs::write(
        path.join("src/remote.rs"),
        "pub const REMOTE: bool = true;\n",
    )
    .expect("remote source");
    git(path, &["add", "."]).await;
    git(path, &["commit", "-m", "initial"]).await;
}

struct StaticChangeRequestLookup {
    source: CheckoutSourceContext,
    summary: ChangeRequestSummary,
    resolves: AtomicUsize,
}

/// Models a host from before the checkout change-request watch existed.
struct LegacyChangeRequestService {
    list_harnesses_calls: AtomicUsize,
}

#[async_trait]
impl RpcService for LegacyChangeRequestService {
    async fn handle(&self, method: &str, _params: serde_json::Value) -> Result<RpcReply, RpcError> {
        match method {
            methods::LIST_HARNESSES => {
                self.list_harnesses_calls.fetch_add(1, Ordering::AcqRel);
                RpcReply::value(&serde_json::json!([]))
            }
            other => Err(RpcError::UnknownMethod(other.into())),
        }
    }
}

#[async_trait]
impl CheckoutChangeRequestLookup for StaticChangeRequestLookup {
    async fn inspect_checkout(
        &self,
        _cwd: &std::path::Path,
    ) -> Result<CheckoutSourceContext, ChangeRequestError> {
        Ok(self.source.clone())
    }

    async fn resolve_github_source(
        &self,
        _source: &CheckoutSourceContext,
    ) -> Result<Option<ChangeRequestSummary>, ChangeRequestError> {
        self.resolves.fetch_add(1, Ordering::AcqRel);
        Ok(Some(self.summary.clone()))
    }
}

fn init_git_repo(path: &std::path::Path) {
    std::fs::create_dir_all(path).expect("create git fixture");
    let status = std::process::Command::new("git")
        .args(["init", "-q", "-b", "main"])
        .current_dir(path)
        .status()
        .expect("spawn git init");
    assert!(status.success(), "git init failed");
}

fn change_request_lookup(root: &std::path::Path) -> Arc<StaticChangeRequestLookup> {
    Arc::new(StaticChangeRequestLookup {
        source: CheckoutSourceContext {
            checkout_root: root.to_owned(),
            branch: BranchHeadContext::resolve(
                "feature/status",
                Some("origin/feature/status"),
                Some("origin"),
                Some("https://github.com/acme/zeron.git"),
            ),
            default_branch: Some("main".into()),
        },
        summary: ChangeRequestSummary {
            provider: "github".into(),
            number: 90,
            title: "Stream checkout pull request".into(),
            url: "https://github.com/acme/zeron/pull/90".into(),
            state: ChangeRequestState::Open,
            base_ref: "main".into(),
            head_ref: "feature/status".into(),
        },
        resolves: AtomicUsize::new(0),
    })
}

/// Exercise the device-room wire format used by the native iOS relay client,
/// without routing through another desktop engine first.
async fn simulated_ios_change_request(
    relay_url: &str,
    conn_id: &str,
    cwd: &std::path::Path,
) -> serde_json::Value {
    let ws_url = relay_url.replacen("http://", "ws://", 1);
    let url = format!("{ws_url}/device/device-b/ws?role=client&connId={conn_id}&token=ios-token");
    let (mut socket, _) = tokio_tungstenite::connect_async(&url)
        .await
        .expect("iOS relay client connects");
    let request = serde_json::json!({
        "id": 7,
        "method": methods::WATCH_CHECKOUT_CHANGE_REQUEST,
        "params": { "cwd": cwd },
    });
    let header = DeviceFrameHeader::new("rpc", "rpc");
    let frame = encode_device_frame(&header, request.to_string().as_bytes()).expect("encode RPC");
    socket
        .send(WsMessage::Binary(frame))
        .await
        .expect("send iOS subscription");

    let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
    loop {
        let message = tokio::time::timeout_at(deadline, socket.next())
            .await
            .expect("iOS item before timeout")
            .expect("iOS relay remains connected")
            .expect("valid iOS relay frame");
        let WsMessage::Binary(bytes) = message else {
            continue;
        };
        let (header, payload) = decode_device_frame(&bytes).expect("decode iOS relay frame");
        assert_eq!(header.k, "rpc");
        let response: serde_json::Value =
            serde_json::from_slice(&payload).expect("decode RPC response");
        assert_eq!(response["id"], 7);
        if let Some(error) = response["err"].as_str() {
            panic!("iOS subscription failed: {error}");
        }
        if let Some(item) = response.get("item") {
            return item.clone();
        }
    }
}

fn assert_public_change_request_payload(item: &serde_json::Value) {
    let mut keys: Vec<_> = item
        .as_object()
        .expect("status object")
        .keys()
        .map(String::as_str)
        .collect();
    keys.sort_unstable();
    assert_eq!(
        keys,
        [
            "branch",
            "changeRequest",
            "checkoutId",
            "cwd",
            "deviceId",
            "updatedAt",
        ]
    );
    let mut summary_keys: Vec<_> = item["changeRequest"]
        .as_object()
        .expect("change request object")
        .keys()
        .map(String::as_str)
        .collect();
    summary_keys.sort_unstable();
    assert_eq!(
        summary_keys,
        [
            "baseRef", "headRef", "number", "provider", "state", "title", "url"
        ]
    );
    let payload = item.to_string();
    assert!(!payload.contains("ios-token"));
    assert!(!payload.to_ascii_lowercase().contains("stderr"));
}

// ---------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn handoff_routes_to_the_source_host_and_requires_its_capability() {
    let (relay_url, _relay) = fake_device_room().await;
    let dirs = tempfile::tempdir().unwrap();
    let cwd = dirs.path().join("work");
    std::fs::create_dir_all(&cwd).unwrap();
    let core_b = assemble(&dirs.path().join("b"), "device-b");
    core_b
        .workspace
        .create_space(
            "handoff-space",
            "device-b",
            cwd.to_str().unwrap(),
            None,
            false,
        )
        .unwrap();
    core_b
        .workspace
        .create_chat("remote-handoff", Some("handoff-space"), None, None, None)
        .unwrap();
    let _host = core_b.start_host_relay(&relay_url);
    let core_a = assemble(&dirs.path().join("a"), "device-a");
    let source = core_b.workspace.chat("remote-handoff").unwrap().unwrap();
    core_a.workspace.import_chat_row(&source).unwrap();
    let mut device = core_b
        .workspace
        .read_devices()
        .unwrap()
        .into_iter()
        .find(|device| device.id == "device-b")
        .unwrap();
    assert!(device.supports(mast_proto::capabilities::CHAT_HANDOFF_V1));
    device.capabilities.clear();
    core_a.workspace.upsert_device_row(&device);
    let mut config = LinkCacheConfig::new(relay_url, Arc::new(StaticToken("test-user".into())));
    config.probe_timeout = Duration::from_secs(5);
    core_a.set_links(LinkCache::new(config));
    let client = mast_rpc::memory_client(core_a.rpc_service());
    let params = serde_json::json!({"chatId":"remote-handoff", "summary":"Continue remotely", "operationId":"remote-handoff-test"});
    for explicit_target in [false, true] {
        let mut request = params.clone();
        if explicit_target {
            request["targetDeviceId"] = "device-b".into();
        }
        let error = client
            .call(methods::HAND_OFF_ORCHESTRATOR, request)
            .await
            .unwrap_err();
        assert!(error.to_string().contains("Update Mast"), "{error}");
    }
    assert!(
        core_b
            .workspace
            .chat_assigned_work_item("remote-handoff", "handoff-space")
            .is_none()
    );
    device
        .capabilities
        .push(mast_proto::capabilities::CHAT_HANDOFF_V1.into());
    core_a.workspace.upsert_device_row(&device);
    let deadline = tokio::time::Instant::now() + Duration::from_secs(15);
    let reply = loop {
        match client
            .call(methods::HAND_OFF_ORCHESTRATOR, params.clone())
            .await
        {
            Ok(reply) => break reply,
            Err(error) => {
                assert!(tokio::time::Instant::now() < deadline, "{error}");
                tokio::time::sleep(Duration::from_millis(50)).await;
            }
        }
    };
    let successor = reply["chatId"].as_str().unwrap();
    assert!(core_b.workspace.chat(successor).unwrap().is_some());
    assert!(core_a.workspace.chat(successor).unwrap().is_none());
    assert!(
        core_b
            .workspace
            .chat_assigned_work_item(successor, "handoff-space")
            .is_some()
    );
    assert_eq!(
        client
            .call(methods::HAND_OFF_ORCHESTRATOR, params)
            .await
            .unwrap()["chatId"],
        successor
    );

    // The explicit choice needs a host that can apply it. Each device keeps
    // its own designation and grant for the chat, with its own settings.
    let mut on_b = core_b.workspace.chat("remote-handoff").unwrap().unwrap();
    on_b.id = "remote-handoff-preferences".into();
    core_b.workspace.import_chat_row(&on_b).unwrap();
    core_a.workspace.import_chat_row(&on_b).unwrap();
    let tokens_a = core_a.sessions.agent_tokens();
    let tokens_b = core_b.sessions.agent_tokens();
    for (tokens, skip_bulk) in [(&tokens_a, true), (&tokens_b, false)] {
        tokens.personal_assistant().set(&on_b).unwrap();
        tokens
            .admin()
            .grant(&on_b.id, "handoff-space", None, skip_bulk);
    }
    let params = serde_json::json!({
        "chatId": on_b.id, "summary": "Continue with preferences",
        "operationId": "remote-handoff-preferences", "archive": true,
    });
    let error = client
        .call(methods::HAND_OFF_ORCHESTRATOR, params.clone())
        .await
        .unwrap_err();
    assert!(error.to_string().contains("Update Mast"), "{error}");
    assert!(!core_b.workspace.chat(&on_b.id).unwrap().unwrap().archived);
    device
        .capabilities
        .push(mast_proto::capabilities::CHAT_HANDOFF_PREFERENCES_V1.into());
    core_a.workspace.upsert_device_row(&device);
    let reply = loop_hand_off(&client, params.clone()).await;
    let successor = reply["chatId"].as_str().unwrap();
    assert!(core_b.workspace.chat(&on_b.id).unwrap().unwrap().archived);
    for (tokens, skip_bulk) in [(&tokens_a, true), (&tokens_b, false)] {
        assert_eq!(
            tokens.personal_assistant().get().unwrap().chat_id,
            successor
        );
        assert!(tokens.admin().live(&on_b.id).is_none());
        let grant = tokens.admin().live(successor).unwrap();
        assert_eq!(grant.space_id, "handoff-space");
        assert_eq!(grant.skip_bulk_confirmation, skip_bulk);
    }
    tokens_a.personal_assistant().set(&on_b).unwrap();
    assert_eq!(
        client
            .call(methods::HAND_OFF_ORCHESTRATOR, params)
            .await
            .unwrap()["chatId"],
        successor
    );
    assert_eq!(
        tokens_a.personal_assistant().get().unwrap().chat_id,
        on_b.id
    );

    // An older client omits the archive choice. Both capable devices
    // still transfer their own roles and keep this plain predecessor active.
    on_b.id = "remote-handoff-legacy".into();
    core_b.workspace.import_chat_row(&on_b).unwrap();
    core_a.workspace.import_chat_row(&on_b).unwrap();
    for (tokens, skip_bulk) in [(&tokens_a, true), (&tokens_b, false)] {
        tokens.personal_assistant().set(&on_b).unwrap();
        tokens
            .admin()
            .grant(&on_b.id, "handoff-space", None, skip_bulk);
    }
    let params = serde_json::json!({
        "chatId": on_b.id, "summary": "Continue from an older client",
        "operationId": "remote-handoff-legacy",
    });
    let reply = loop_hand_off(&client, params).await;
    let successor = reply["chatId"].as_str().unwrap();
    assert!(!core_b.workspace.chat(&on_b.id).unwrap().unwrap().archived);
    for (tokens, skip_bulk) in [(&tokens_a, true), (&tokens_b, false)] {
        assert_eq!(
            tokens.personal_assistant().get().unwrap().chat_id,
            successor
        );
        assert!(tokens.admin().live(&on_b.id).is_none());
        let grant = tokens.admin().live(successor).unwrap();
        assert_eq!(grant.space_id, "handoff-space");
        assert_eq!(grant.skip_bulk_confirmation, skip_bulk);
    }

    core_a.shutdown().await;
    core_b.shutdown().await;
}

struct LoseHandoffReply {
    engine: Arc<mast_engine::EngineRpc>,
    handoff_completed: tokio::sync::Notify,
}

#[async_trait]
impl RpcService for LoseHandoffReply {
    async fn handle(&self, method: &str, params: serde_json::Value) -> Result<RpcReply, RpcError> {
        let reply = self.engine.handle(method, params).await?;
        if method == methods::HAND_OFF_ORCHESTRATOR {
            self.handoff_completed.notify_one();
            return std::future::pending().await;
        }
        Ok(reply)
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn lost_forwarded_handoff_reply_recovers_roles_after_restart_and_sync() {
    verify_lost_forwarded_handoff(false, false).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn lost_forwarded_handoff_preserves_role_edits_before_sync() {
    verify_lost_forwarded_handoff(true, false).await;
    verify_lost_forwarded_handoff(true, true).await;
}

async fn verify_lost_forwarded_handoff(edited: bool, initially_absent: bool) {
    use mast_proto::work_outline::{derive_id, roles};

    let (relay_url, _relay) = fake_device_room().await;
    let dirs = tempfile::tempdir().unwrap();
    let cwd = dirs.path().join("work");
    std::fs::create_dir_all(&cwd).unwrap();
    let origin_dir = dirs.path().join("origin");
    let origin = assemble(&origin_dir, "origin");
    let owner = assemble(&dirs.path().join("owner"), "owner");
    owner
        .workspace
        .create_space("space", "owner", cwd.to_str().unwrap(), None, false)
        .unwrap();
    owner
        .workspace
        .create_chat("source", Some("space"), None, None, None)
        .unwrap();
    let source = owner.workspace.chat("source").unwrap().unwrap();
    origin.workspace.import_chat_row(&source).unwrap();
    let device = owner
        .workspace
        .read_devices()
        .unwrap()
        .into_iter()
        .find(|device| device.id == "owner")
        .unwrap();
    origin.workspace.upsert_device_row(&device);
    let tokens = origin.sessions.agent_tokens();
    let grant = (!initially_absent).then(|| tokens.admin().grant("source", "space", None, true));
    let assistant = tokens.personal_assistant().set(&source).unwrap();
    drop(tokens);

    let host = Arc::new(LoseHandoffReply {
        engine: owner.rpc_service(),
        handoff_completed: tokio::sync::Notify::new(),
    });
    let _host = HostRelay::spawn(
        HostRelayConfig::new(
            &relay_url,
            "owner",
            Arc::new(StaticToken("test-user".into())),
        ),
        host.clone(),
        Arc::new(|_| {}),
    );
    let mut config = LinkCacheConfig::new(relay_url, Arc::new(StaticToken("test-user".into())));
    config.probe_timeout = Duration::from_secs(5);
    origin.set_links(LinkCache::new(config));
    let client = mast_rpc::memory_client(origin.rpc_service());
    let request = tokio::spawn(async move {
        client
            .call(
                methods::HAND_OFF_ORCHESTRATOR,
                serde_json::json!({
                    "chatId": "source", "summary": "Continue remotely",
                    "operationId": "lost-forwarded-handoff"
                }),
            )
            .await
    });
    tokio::time::timeout(Duration::from_secs(10), host.handoff_completed.notified())
        .await
        .unwrap();
    assert!(!request.is_finished(), "the host did not return its reply");
    request.abort();
    let _ = request.await;
    let successor = derive_id("lost-forwarded-handoff", roles::CHAT);
    let row = owner
        .workspace
        .registry_row(mast_doc::KIND_CHATS, &successor)
        .unwrap();
    origin.shutdown().await;
    drop(origin);

    // The new engine and client have no request payload or reply. The
    // registry row arrives after startup, as it would after reconnect.
    let restarted = assemble(&origin_dir, "origin");
    let tokens = restarted.sessions.agent_tokens();
    assert_eq!(tokens.admin().live("source"), grant);
    assert_eq!(tokens.personal_assistant().get(), Some(assistant.clone()));
    let edits = edited.then(|| {
        let grant = tokens.admin().grant("source", "space", None, false);
        let assistant = tokens.personal_assistant().set(&source).unwrap();
        (grant, assistant)
    });
    assert!(
        restarted
            .workspace
            .apply_registry_rows(row.seq.max(1), vec![row])
    );
    let pending_path = origin_dir.join("pending-role-handoffs.json");
    tokio::time::timeout(Duration::from_secs(5), async {
        while std::fs::read_to_string(&pending_path).unwrap() != "[]" {
            tokio::time::sleep(Duration::from_millis(15)).await;
        }
    })
    .await
    .unwrap();
    if let Some((grant, assistant)) = edits {
        assert_eq!(tokens.admin().live("source"), Some(grant));
        assert!(tokens.admin().live(&successor).is_none());
        assert_eq!(tokens.personal_assistant().get(), Some(assistant));
    } else {
        assert!(tokens.admin().live("source").is_none());
        assert_eq!(
            tokens.admin().live(&successor),
            grant.map(|grant| mast_proto::AdminGrant {
                chat_id: successor.clone(),
                ..grant
            })
        );
        assert_eq!(
            tokens.personal_assistant().get(),
            Some(mast_proto::PersonalAssistant {
                chat_id: successor,
                chain: vec!["source".into()],
                ..assistant
            })
        );
    }
    restarted.shutdown().await;
    owner.shutdown().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn forwarded_handoff_resume_uses_the_original_role_observations_before_sync() {
    use mast_engine::work_outline_launch::LaunchStep;
    use mast_proto::{StandingRoleKind, derive_id, roles};

    let (relay_url, _relay) = fake_device_room().await;
    let dirs = tempfile::tempdir().unwrap();
    let cwd = dirs.path().join("work");
    std::fs::create_dir_all(&cwd).unwrap();
    let owner = assemble(&dirs.path().join("owner"), "owner");
    let origin = assemble(&dirs.path().join("origin"), "origin");
    owner
        .workspace
        .create_space("space", "owner", cwd.to_str().unwrap(), None, false)
        .unwrap();
    owner
        .workspace
        .create_chat("source", Some("space"), None, None, None)
        .unwrap();
    let item = owner.workspace.ensure_chat_work_item("source").unwrap();
    // Only a project can have a Manager, and handoff recovery checks it.
    mast_rpc::memory_client(owner.rpc_service())
        .call(
            methods::WORK_OUTLINE_MUTATE,
            serde_json::json!({"op":"updateWorkItem","workItemId":item,
                "changes":{"isProject":true},"operationId":"forwarded-resume-mark"}),
        )
        .await
        .unwrap();
    owner
        .workspace
        .adopt_standing_role(StandingRoleKind::Manager, &item, "source", &[])
        .unwrap();
    let source = owner.workspace.chat("source").unwrap().unwrap();
    origin.workspace.import_chat_row(&source).unwrap();
    let device = owner
        .workspace
        .read_devices()
        .unwrap()
        .into_iter()
        .find(|device| device.id == "owner")
        .unwrap();
    origin.workspace.upsert_device_row(&device);
    let tokens = origin.sessions.agent_tokens();
    tokens.admin().grant("source", "space", None, false);
    tokens.personal_assistant().set(&source).unwrap();

    let host = owner.rpc_service();
    host.inject_launch_fault(Some(LaunchStep::TurnQueued));
    let _host = HostRelay::spawn(
        HostRelayConfig::new(
            &relay_url,
            "owner",
            Arc::new(StaticToken("test-user".into())),
        ),
        host,
        Arc::new(|_| {}),
    );
    let mut config = LinkCacheConfig::new(relay_url, Arc::new(StaticToken("test-user".into())));
    config.probe_timeout = Duration::from_secs(5);
    origin.set_links(LinkCache::new(config));
    let client = mast_rpc::memory_client(origin.rpc_service());
    let mut params = serde_json::json!({
        "chatId": "source", "summary": "Continue remotely", "archive": false,
        "operationId": "original-forwarded-handoff",
    });
    let deadline = tokio::time::Instant::now() + Duration::from_secs(15);
    loop {
        let result = client
            .call(methods::HAND_OFF_ORCHESTRATOR, params.clone())
            .await;
        let error = result.unwrap_err().to_string();
        if error.contains("injected fault after TurnQueued") {
            break;
        }
        assert!(tokio::time::Instant::now() < deadline, "{error}");
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    let renewed = tokens.admin().grant("source", "space", None, true);
    let reassigned = tokens.personal_assistant().set(&source).unwrap();

    params["operationId"] = "fresh-forwarded-handoff".into();
    let reply = client
        .call(methods::HAND_OFF_ORCHESTRATOR, params)
        .await
        .unwrap();
    let successor = derive_id("original-forwarded-handoff", roles::CHAT);
    assert_eq!(reply["chatId"], successor);
    assert!(
        origin.workspace.chat(&successor).unwrap().is_none(),
        "registry has not synced"
    );
    assert_eq!(tokens.admin().live("source"), Some(renewed));
    assert!(tokens.admin().live(&successor).is_none());
    assert_eq!(tokens.personal_assistant().get(), Some(reassigned));
    assert_eq!(
        std::fs::read_to_string(dirs.path().join("origin/pending-role-handoffs.json")).unwrap(),
        "[]"
    );
    origin.shutdown().await;
    owner.shutdown().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn role_handoff_needs_a_host_that_moves_roles_but_plain_handoff_does_not() {
    use mast_proto::StandingRoleKind;
    let (relay_url, _relay) = fake_device_room().await;
    let dirs = tempfile::tempdir().unwrap();
    let cwd = dirs.path().join("work");
    std::fs::create_dir_all(&cwd).unwrap();
    let core_b = assemble(&dirs.path().join("b"), "device-b");
    core_b.workspace.create_space("role-space", "device-b", cwd.to_str().unwrap(), None, false).unwrap();
    for id in ["role-remote", "plain-remote"] {
        core_b.workspace.create_chat(id, Some("role-space"), None, None, None).unwrap();
    }
    let item = core_b.workspace.ensure_chat_work_item("role-remote").unwrap();
    let role = core_b.workspace.adopt_standing_role(StandingRoleKind::Manager, &item, "role-remote", &[]).unwrap();
    let _host = core_b.start_host_relay(&relay_url);
    let core_a = assemble(&dirs.path().join("a"), "device-a");
    for id in ["role-remote", "plain-remote"] {
        core_a.workspace.import_chat_row(&core_b.workspace.chat(id).unwrap().unwrap()).unwrap();
    }
    // The role row reaches device A the way production rows do: through the registry.
    let row = core_b.workspace.registry_row(mast_doc::registry::KIND_STANDING_ROLES, &role.id).unwrap();
    assert!(core_a.workspace.apply_registry_rows(row.seq.max(1), vec![row]));
    assert_eq!(core_a.workspace.standing_role_chat(StandingRoleKind::Manager, &item).as_deref(), Some("role-remote"));

    // Device B advertises plain hand-off support, as a build before roles did.
    let mut device = core_b.workspace.read_devices().unwrap().into_iter().find(|d| d.id == "device-b").unwrap();
    device.capabilities = vec![mast_proto::capabilities::CHAT_HANDOFF_V1.into()];
    core_a.workspace.upsert_device_row(&device);
    let mut config = LinkCacheConfig::new(relay_url, Arc::new(StaticToken("test-user".into())));
    config.probe_timeout = Duration::from_secs(5);
    core_a.set_links(LinkCache::new(config));
    let client = mast_rpc::memory_client(core_a.rpc_service());

    let chats_before = core_b.workspace.read_chats().unwrap().len();
    let role_params = serde_json::json!({"chatId":"role-remote", "summary":"Continue the role", "operationId":"role-remote-op"});
    for explicit_target in [false, true] {
        let mut request = role_params.clone();
        if explicit_target {
            request["targetDeviceId"] = "device-b".into();
        }
        let error = client.call(methods::HAND_OFF_ORCHESTRATOR, request).await.unwrap_err();
        assert!(error.to_string().contains("manager or assistant"), "{error}");
    }
    assert_eq!(core_b.workspace.read_chats().unwrap().len(), chats_before, "nothing was started");
    assert_eq!(core_b.workspace.standing_role_chat(StandingRoleKind::Manager, &item).as_deref(), Some("role-remote"));

    // An ordinary chat on the same host still hands off.
    let plain = loop_hand_off(&client, serde_json::json!({"chatId":"plain-remote", "summary":"Continue plainly", "operationId":"plain-remote-op"})).await;
    assert!(core_b.workspace.chat(plain["chatId"].as_str().unwrap()).unwrap().is_some());

    // A host that moves roles but predates Manager behavior would run the
    // Manager unrestricted and without its role: still refused.
    device.capabilities.push(mast_proto::capabilities::STANDING_ROLE_HANDOFF_V1.into());
    core_a.workspace.upsert_device_row(&device);
    let error = client.call(methods::HAND_OFF_ORCHESTRATOR, role_params.clone()).await.unwrap_err();
    assert!(error.to_string().contains("manager chat"), "{error}");
    assert_eq!(core_b.workspace.standing_role_chat(StandingRoleKind::Manager, &item).as_deref(), Some("role-remote"));

    // Once the host advertises both, the role chat goes through and the role moves.
    device.capabilities.push(mast_proto::capabilities::MANAGER_ROLE_V1.into());
    core_a.workspace.upsert_device_row(&device);
    let reply = loop_hand_off(&client, role_params).await;
    let successor = reply["chatId"].as_str().unwrap();
    assert_eq!(core_b.workspace.standing_role_chat(StandingRoleKind::Manager, &item).as_deref(), Some(successor));
    assert!(core_b.workspace.chat("role-remote").unwrap().unwrap().is_standing_role_predecessor());
    core_a.shutdown().await;
    core_b.shutdown().await;
}

async fn loop_hand_off(client: &mast_rpc::RpcClient, params: serde_json::Value) -> serde_json::Value {
    let deadline = tokio::time::Instant::now() + Duration::from_secs(15);
    loop {
        match client.call(methods::HAND_OFF_ORCHESTRATOR, params.clone()).await {
            Ok(reply) => return reply,
            Err(error) => {
                assert!(tokio::time::Instant::now() < deadline, "{error}");
                tokio::time::sleep(Duration::from_millis(50)).await;
            }
        }
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn adopt_manager_chat_routes_to_the_chats_host_and_requires_its_capability() {
    let (relay_url, _relay) = fake_device_room().await;
    let dirs = tempfile::tempdir().unwrap();
    let cwd = dirs.path().join("work");
    std::fs::create_dir_all(&cwd).unwrap();
    let core_b = assemble(&dirs.path().join("b"), "device-b");
    core_b.workspace.create_space("adopt-space", "device-b", cwd.to_str().unwrap(), None, false).unwrap();
    core_b.workspace.create_chat("remote-adopt", Some("adopt-space"), None, None, None).unwrap();
    let on_b = mast_rpc::memory_client(core_b.rpc_service());
    on_b.call(methods::WORK_OUTLINE_MUTATE, serde_json::json!({"op":"createWorkItem","spaceId":"adopt-space","title":"Remote project","operationId":"adopt-project"})).await.unwrap();
    let project = mast_proto::work_outline::derive_id("adopt-project", mast_proto::work_outline::roles::ITEM);
    on_b.call(methods::WORK_OUTLINE_MUTATE, serde_json::json!({"op":"updateWorkItem","workItemId":project,"changes":{"isProject":true},"operationId":"adopt-mark"})).await.unwrap();
    let _host = core_b.start_host_relay(&relay_url);
    let core_a = assemble(&dirs.path().join("a"), "device-a");
    let source = core_b.workspace.chat("remote-adopt").unwrap().unwrap();
    core_a.workspace.import_chat_row(&source).unwrap();
    let mut device = core_b.workspace.read_devices().unwrap().into_iter().find(|device| device.id == "device-b").unwrap();
    assert!(device.supports(mast_proto::capabilities::MANAGER_ADOPT_V1));
    device.capabilities.clear();
    core_a.workspace.upsert_device_row(&device);
    let mut config = LinkCacheConfig::new(relay_url, Arc::new(StaticToken("test-user".into())));
    config.probe_timeout = Duration::from_secs(5);
    core_a.set_links(LinkCache::new(config));
    let client = mast_rpc::memory_client(core_a.rpc_service());
    let params = serde_json::json!({"projectItemId": project, "chatId": "remote-adopt", "operationId": "remote-adopt-op"});
    let error = client.call(methods::ADOPT_MANAGER_CHAT, params.clone()).await.unwrap_err();
    assert!(error.to_string().contains("Update Mast"), "{error}");
    assert!(core_b.workspace.standing_role(mast_proto::StandingRoleKind::Manager, &project).is_none_or(|role| role.current_chat_id.is_none()));
    device.capabilities.push(mast_proto::capabilities::MANAGER_ADOPT_V1.into());
    core_a.workspace.upsert_device_row(&device);
    // An item role goes only to a host that reads `role`: this one would
    // ignore it and fill the Manager slot instead.
    let mut item_role = params.clone();
    item_role["role"] = serde_json::json!("lead");
    let error = client.call(methods::ADOPT_MANAGER_CHAT, item_role).await.unwrap_err();
    assert!(error.to_string().contains("to use this chat in this role"), "{error}");
    let deadline = tokio::time::Instant::now() + Duration::from_secs(15);
    let reply = loop {
        match client.call(methods::ADOPT_MANAGER_CHAT, params.clone()).await {
            Ok(reply) => break reply,
            Err(error) => {
                assert!(tokio::time::Instant::now() < deadline, "{error}");
                tokio::time::sleep(Duration::from_millis(50)).await;
            }
        }
    };
    assert_eq!(reply["role"]["currentChatId"], "remote-adopt");
    assert_eq!(core_b.workspace.standing_role_chat(mast_proto::StandingRoleKind::Manager, &project).as_deref(), Some("remote-adopt"));
    // A retry through the same route replays instead of failing.
    assert_eq!(client.call(methods::ADOPT_MANAGER_CHAT, params).await.unwrap()["replayed"], true);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn checkout_change_request_stream_matches_locally_and_through_device_routing() {
    let (relay_url, _relay) = fake_device_room().await;
    let dirs = tempfile::tempdir().expect("tempdir");
    let checkout = dirs.path().join("checkout");
    init_git_repo(&checkout);

    let mut core_b = assemble(&dirs.path().join("b"), "device-b");
    core_b
        .workspace
        .create_space(
            "space-pr",
            "device-b",
            &checkout.to_string_lossy(),
            None,
            true,
        )
        .expect("checkout space");
    let lookup = change_request_lookup(&checkout);
    core_b.change_requests =
        CheckoutChangeRequests::new(core_b.repos.clone(), "device-b", lookup.clone());
    let local_client = mast_rpc::memory_client(core_b.rpc_service());
    let rejected = match local_client
        .subscribe_checked(
            methods::WATCH_CHECKOUT_CHANGE_REQUEST,
            serde_json::json!({ "cwd": dirs.path().join("not-registered") }),
        )
        .await
    {
        Ok(_) => panic!("unregistered cwd must be rejected"),
        Err(error) => error,
    };
    assert!(rejected.to_string().contains("not a known checkout"));
    let mut local = local_client
        .subscribe_checked(
            methods::WATCH_CHECKOUT_CHANGE_REQUEST,
            serde_json::json!({ "cwd": checkout }),
        )
        .await
        .expect("local change request subscribe");
    let local_frame = local.recv().await.expect("local initial frame");

    let _host = core_b.start_host_relay(&relay_url);
    let core_a = assemble(&dirs.path().join("a"), "device-a");
    let mut link_config =
        LinkCacheConfig::new(relay_url.clone(), Arc::new(StaticToken("test-user".into())));
    link_config.probe_timeout = Duration::from_secs(5);
    core_a.set_links(LinkCache::new(link_config));
    let client = mast_rpc::memory_client(core_a.rpc_service());

    let deadline = tokio::time::Instant::now() + Duration::from_secs(15);
    let mut remote = loop {
        match client
            .subscribe_checked(
                methods::WATCH_CHECKOUT_CHANGE_REQUEST,
                serde_json::json!({
                    "cwd": checkout,
                    "targetDeviceId": "device-b",
                }),
            )
            .await
        {
            Ok(stream) => break stream,
            Err(error) => {
                assert!(
                    tokio::time::Instant::now() < deadline,
                    "relay never came up: {error}"
                );
                tokio::time::sleep(Duration::from_millis(200)).await;
            }
        }
    };
    let remote_frame = tokio::time::timeout(Duration::from_secs(5), remote.recv())
        .await
        .expect("remote frame before timeout")
        .expect("remote initial frame");
    assert_eq!(remote_frame, local_frame);

    // A second desktop subscription and native mobile clients all consume B's
    // host cache. Neither A nor iOS performs its own GitHub lookup.
    let mut second_desktop = client
        .subscribe_checked(
            methods::WATCH_CHECKOUT_CHANGE_REQUEST,
            serde_json::json!({
                "cwd": checkout,
                "targetDeviceId": "device-b",
            }),
        )
        .await
        .expect("second desktop subscription");
    let second_desktop_frame = second_desktop
        .recv()
        .await
        .expect("second desktop initial frame");
    assert_eq!(second_desktop_frame, local_frame);

    let ios_frame = simulated_ios_change_request(&relay_url, "ios-1", &checkout).await;
    assert_eq!(ios_frame, local_frame);
    assert_public_change_request_payload(&ios_frame);

    // Reconnecting creates a new relay peer and receives a fresh initial
    // snapshot from the still-warm host cache.
    let reconnected_ios_frame = simulated_ios_change_request(&relay_url, "ios-2", &checkout).await;
    assert_eq!(reconnected_ios_frame, local_frame);
    assert_eq!(
        lookup.resolves.load(Ordering::Acquire),
        1,
        "all device-boundary subscribers must share one host resolution"
    );

    core_a.disconnect_edge();
    assert!(
        tokio::time::timeout(Duration::from_secs(5), remote.recv())
            .await
            .expect("remote stream closes after link")
            .is_none()
    );

    core_a.shutdown().await;
    core_b.shutdown().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn checkout_change_request_accepts_local_chat_source_root() {
    let dirs = tempfile::tempdir().unwrap();
    let checkout = dirs.path().join("checkout");
    init_git_repo(&checkout);
    let app = checkout.join("app");
    std::fs::create_dir_all(&app).unwrap();
    let root = std::fs::canonicalize(&checkout).unwrap();
    let mut core = assemble(&dirs.path().join("b"), "device-b");
    core.change_requests = CheckoutChangeRequests::new(
        core.repos.clone(), "device-b", change_request_lookup(&checkout),
    );
    core.workspace
        .create_chat("source-root-chat", None, Some("device-b"), None, Some(app.to_string_lossy().into_owned()))
        .unwrap();
    core.workspace
        .set_chat_source_context("source-root-chat", &mast_proto::ConversationSourceContext {
            checkout_id: "checkout".into(),
            repo_root: root.to_string_lossy().into_owned(),
            cwd: app.to_string_lossy().into_owned(),
            branch: "feature/status".into(),
            head_sha: None,
            observed_at: chrono::Utc::now(),
        })
        .unwrap();
    let client = mast_rpc::memory_client(core.rpc_service());
    let mut watch = client
        .subscribe_checked(methods::WATCH_CHECKOUT_CHANGE_REQUEST, serde_json::json!({ "cwd": root }))
        .await.unwrap();
    tokio::time::timeout(Duration::from_secs(5), watch.recv()).await.unwrap().unwrap();
    std::fs::rename(&checkout, dirs.path().join("moved-checkout")).unwrap();
    assert!(client
        .subscribe_checked(methods::WATCH_CHECKOUT_CHANGE_REQUEST, serde_json::json!({ "cwd": root }))
        .await.is_err());
    core.shutdown().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn unsupported_remote_change_request_watch_keeps_the_shared_device_link() {
    let (relay_url, _relay) = fake_device_room().await;
    let dirs = tempfile::tempdir().expect("tempdir");
    let legacy = Arc::new(LegacyChangeRequestService {
        list_harnesses_calls: AtomicUsize::new(0),
    });
    let _legacy_host = HostRelay::spawn(
        HostRelayConfig::new(
            &relay_url,
            "legacy-device",
            Arc::new(StaticToken("test-user".into())),
        ),
        legacy.clone(),
        Arc::new(|_| {}),
    );

    let core = assemble(&dirs.path().join("new"), "new-device");
    let mut link_config =
        LinkCacheConfig::new(relay_url, Arc::new(StaticToken("test-user".into())));
    link_config.probe_timeout = Duration::from_secs(5);
    core.set_links(LinkCache::new(link_config));
    let client = mast_rpc::memory_client(core.rpc_service());

    // The host can take a moment to attach to the room. Once attached, an old
    // host rejects only the capability added by this version.
    let deadline = tokio::time::Instant::now() + Duration::from_secs(15);
    for watch_method in [
        methods::WATCH_CHECKOUT_CHANGE_REQUEST,
        methods::WATCH_WORKSPACE_GIT_STATUS,
    ] {
        loop {
            match client
                .subscribe_checked(
                    watch_method,
                    serde_json::json!({
                        "cwd": "/legacy-checkout",
                        "targetDeviceId": "legacy-device",
                    }),
                )
                .await
            {
                Err(RpcError::UnknownMethod(method)) => {
                    assert_eq!(method, watch_method);
                    break;
                }
                Ok(_) => panic!("legacy host must reject the change-request watch"),
                Err(error) => {
                    assert!(
                        tokio::time::Instant::now() < deadline,
                        "legacy host never came up: {error}"
                    );
                    tokio::time::sleep(Duration::from_millis(200)).await;
                }
            }
        }
    }

    let harnesses = client
        .call(
            methods::LIST_HARNESSES,
            serde_json::json!({ "targetDeviceId": "legacy-device" }),
        )
        .await
        .expect("a capability rejection must not sever the shared link");
    assert_eq!(harnesses, serde_json::json!([]));
    assert_eq!(
        legacy.list_harnesses_calls.load(Ordering::Acquire),
        2,
        "one readiness probe and one forwarded call prove the existing link was reused"
    );

    core.shutdown().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn git_status_is_computed_on_the_checkout_host_through_the_relay() {
    let (relay_url, _relay) = fake_device_room().await;
    let dirs = tempfile::tempdir().unwrap();
    let root = dirs.path().join("checkout");
    init_git_repo(&root);
    std::fs::create_dir(root.join("new")).unwrap();
    std::fs::write(root.join("new/remote.rs"), "// host only\n").unwrap();
    let host = assemble(&dirs.path().join("host"), "host-device");
    host.workspace
        .create_space(
            "remote-space",
            "host-device",
            &root.to_string_lossy(),
            None,
            true,
        )
        .unwrap();
    host.workspace
        .create_chat("remote-chat", Some("remote-space"), None, None, None)
        .unwrap();
    host.diff_sync.reconcile_now().await;
    let local_client = mast_rpc::memory_client(host.rpc_service());
    let mut local = local_client
        .subscribe_checked(
            methods::WATCH_WORKSPACE_GIT_STATUS,
            serde_json::json!({"chatId": "remote-chat"}),
        )
        .await
        .unwrap();
    let expected = tokio::time::timeout(Duration::from_secs(15), async {
        loop {
            let frame = local.recv().await.unwrap();
            if !frame["status"].is_null() {
                break frame;
            }
        }
    })
    .await
    .unwrap();
    assert_eq!(expected["status"]["files"][0]["path"], "new/remote.rs");
    assert_eq!(expected["status"]["deviceId"], "host-device");
    assert!(expected["status"].get("patch").is_none());

    let _host_relay = host.start_host_relay(&relay_url);
    let consumer = assemble(&dirs.path().join("consumer"), "consumer-device");
    let mut config = LinkCacheConfig::new(relay_url, Arc::new(StaticToken("test-user".into())));
    config.probe_timeout = Duration::from_secs(5);
    consumer.set_links(LinkCache::new(config));
    let client = mast_rpc::memory_client(consumer.rpc_service());
    // The consumer has no corresponding space/chat: resolving locally must fail.
    assert!(
        client
            .subscribe_checked(
                methods::WATCH_WORKSPACE_GIT_STATUS,
                serde_json::json!({"chatId": "remote-chat"})
            )
            .await
            .is_err()
    );
    let deadline = tokio::time::Instant::now() + Duration::from_secs(15);
    let mut remote = loop {
        match client
            .subscribe_checked(
                methods::WATCH_WORKSPACE_GIT_STATUS,
                serde_json::json!({"chatId": "remote-chat", "targetDeviceId": "host-device"}),
            )
            .await
        {
            Ok(stream) => break stream,
            Err(error) => {
                assert!(
                    tokio::time::Instant::now() < deadline,
                    "relay unavailable: {error}"
                );
                tokio::time::sleep(Duration::from_millis(200)).await;
            }
        }
    };
    let actual = tokio::time::timeout(Duration::from_secs(5), remote.recv())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(actual, expected);
    drop(remote);
    consumer.shutdown().await;
    host.shutdown().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn target_device_id_routes_over_the_relay() {
    let (relay_url, _relay) = fake_device_room().await;
    let dirs = tempfile::tempdir().expect("tempdir");

    // Engine B hosts its device room on the fake relay.
    let core_b = assemble(&dirs.path().join("b"), "device-b");
    let _host = core_b.start_host_relay(&relay_url);

    // Engine A dials peers through the same relay.
    let core_a = assemble(&dirs.path().join("a"), "device-a");
    let mut link_config =
        LinkCacheConfig::new(relay_url.clone(), Arc::new(StaticToken("test-user".into())));
    link_config.probe_timeout = Duration::from_secs(5);
    core_a.set_links(LinkCache::new(link_config));

    // Seed a transcript on B only — proves reads come from B, not A's (empty) doc.
    let handle_b = core_b.doc_host.open("chat-remote").expect("open chat on B");
    handle_b
        .write_user_message("m-b-1", "hello from B", 1_000)
        .expect("write user message");

    let client = mast_rpc::memory_client(core_a.rpc_service());

    // Our own id in targetDeviceId: handled locally, no forward.
    let local = client
        .call(
            methods::LIST_HARNESSES,
            serde_json::json!({ "targetDeviceId": "device-a" }),
        )
        .await
        .expect("local list");
    assert!(local.is_array());

    // Unary forward: ListHarnesses answered by B through the relay. (The host relay
    // dials with backoff; retry until its session is up.)
    let deadline = tokio::time::Instant::now() + Duration::from_secs(15);
    let remote = loop {
        match client
            .call(
                methods::LIST_HARNESSES,
                serde_json::json!({ "targetDeviceId": "device-b" }),
            )
            .await
        {
            Ok(value) => break value,
            Err(err) => {
                assert!(
                    tokio::time::Instant::now() < deadline,
                    "relay never came up: {err}"
                );
                tokio::time::sleep(Duration::from_millis(200)).await;
            }
        }
    };
    assert!(remote.is_array());

    // Generated media uses the same jail locally and over a targeted peer RPC.
    let generated_root = dirs.path().join("generated_images");
    std::fs::create_dir_all(&generated_root).unwrap();
    let source = generated_root.join("codex.png");
    let payload = b"\x89PNG\r\n\x1a\nremote-generated-image";
    std::fs::write(&source, payload).unwrap();
    let image = core_b
        .uploads
        .import_generated_image(&source, &generated_root, "chat-remote\0image")
        .unwrap();
    let local_b = mast_rpc::memory_client(core_b.rpc_service());
    let local_image = local_b
        .call(
            methods::READ_ATTACHMENT_CHUNK,
            serde_json::json!({"path": image.path, "offset": 0}),
        )
        .await
        .unwrap();
    let remote_image = client
        .call(
            methods::READ_ATTACHMENT_CHUNK,
            serde_json::json!({"path": image.path, "offset": 0, "targetDeviceId": "device-b"}),
        )
        .await
        .unwrap();
    assert_eq!(remote_image, local_image);
    assert_eq!(remote_image["mimeType"], "image/png");
    assert_eq!(remote_image["done"], true);
    assert!(
        client
            .call(
                methods::READ_ATTACHMENT_CHUNK,
                serde_json::json!({"path": source, "offset": 0, "targetDeviceId": "device-b"})
            )
            .await
            .is_err()
    );

    // The add-space picker's exact call: browse a folder ON B from A's IPC
    // surface (ListFolders + targetDeviceId, relay-forwarded).
    let browse_dir = dirs.path().join("b-folders");
    std::fs::create_dir_all(browse_dir.join("project-x")).expect("browse fixture");
    let listing = client
        .call(
            methods::LIST_FOLDERS,
            serde_json::json!({
                "path": browse_dir.to_string_lossy(),
                "targetDeviceId": "device-b",
            }),
        )
        .await
        .expect("remote ListFolders");
    let names: Vec<&str> = listing["entries"]
        .as_array()
        .expect("entries array")
        .iter()
        .filter_map(|e| e["name"].as_str())
        .collect();
    assert!(
        names.contains(&"project-x"),
        "remote folder listing must come from B's filesystem: {names:?}"
    );

    // Streaming proxy: WatchDocMessages against B's doc from A's IPC surface.
    let mut stream = client
        .subscribe(
            methods::WATCH_DOC_MESSAGES,
            serde_json::json!({ "chatId": "chat-remote", "targetDeviceId": "device-b" }),
        )
        .await
        .expect("remote subscribe");
    // The watch emits its current value first ([] if B's publish pass hasn't run yet),
    // then re-emits on every doc change — read until B's entry arrives.
    let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
    loop {
        let item = tokio::time::timeout_at(deadline, stream.recv())
            .await
            .expect("remote transcript before timeout")
            .expect("stream alive");
        if item.to_string().contains("hello from B") {
            break;
        }
    }

    // Unary forward with side effects: QueueCommand lands (and executes) on B.
    let command = serde_json::to_value(SessionCommandPayload::Run {
        request: RunRequest {
            origin: Default::default(),
            scheduled_task: None, scheduled_notion_writes: None, approval_rules: false,
            prompt: "run remotely".into(),
            harness: None,
            model: None,
            reasoning: None,
            model_options: serde_json::Map::new(),
            cwd: "/tmp".into(),
            sandbox: SandboxLevel::WorkspaceWrite,
            auto_approve: true,
            attachments: Vec::new(),
            worktree: None,
            resume: None,
            fork_from: None,
            instructions: None,
        },
        message_id: "m-a-1".into(),
    })
    .expect("serialize command");
    let queued = client
        .call(
            methods::QUEUE_COMMAND,
            serde_json::json!({
                "chatId": "chat-remote",
                "targetDeviceId": "device-b",
                "command": command,
            }),
        )
        .await
        .expect("queue on B");
    let command_id = queued["commandId"]
        .as_str()
        .expect("command id")
        .to_string();
    let commands = handle_b.doc().read_commands().expect("read B commands");
    assert!(
        commands.iter().any(|c| c.id == command_id),
        "command must live in B's doc"
    );

    // Project Actions are also device-routed and persist only in B's private
    // profile store. A versioned project file only contributes import offers.
    let project_root = dirs.path().join("project-on-b");
    std::fs::create_dir_all(&project_root).expect("project root on B");
    git(&project_root, &["init", "-b", "main"]).await;
    std::fs::write(project_root.join("README.md"), "host B\n").expect("seed repo on B");
    std::fs::write(
        project_root.join("mast.json"),
        r#"{"actions":[{"name":"Lint","command":"pnpm lint","icon":"lint"}]}"#,
    )
    .expect("project file");
    git(&project_root, &["add", "."]).await;
    git(&project_root, &["commit", "-m", "seed"]).await;
    core_b
        .workspace
        .create_space(
            "space-actions",
            "device-b",
            &project_root.to_string_lossy(),
            None,
            true,
        )
        .expect("space row on B");
    let listed = client
        .call(
            methods::LIST_PROJECT_ACTIONS,
            serde_json::json!({
                "spaceId": "space-actions",
                "targetDeviceId": "device-b",
            }),
        )
        .await
        .expect("list remote Actions");
    assert_eq!(listed["actions"].as_array().unwrap().len(), 0);
    assert_eq!(listed["importableActions"].as_array().unwrap().len(), 1);

    let saved = client
        .call(
            methods::UPSERT_PROJECT_ACTION,
            serde_json::json!({
                "spaceId": "space-actions",
                "targetDeviceId": "device-b",
                "action": {
                    "name": "Lint",
                    "command": "printf 'remote-action\\n' > action-marker; if [ -n \"$MAST_WORKTREE_PATH\" ]; then printf 'ROOT=%s\\nWT=%s\\nCWD=%s\\n' \"$MAST_PROJECT_ROOT\" \"$MAST_WORKTREE_PATH\" \"$PWD\" > setup-marker; fi; printf 'remote-action\\n'",
                    "icon": "lint",
                    "runOnWorktreeCreate": true,
                },
            }),
        )
        .await
        .expect("save remote Action");
    let action_id = saved["actions"][0]["id"]
        .as_str()
        .expect("normalized action id")
        .to_string();
    assert!(saved["importableActions"].as_array().unwrap().is_empty());
    assert_eq!(
        core_b
            .project_actions
            .actions("space-actions", &project_root)
            .expect("B store")
            .len(),
        1
    );
    assert!(
        core_a
            .project_actions
            .actions("space-actions", &project_root)
            .expect("A store")
            .is_empty(),
        "the forwarding engine must not persist the command"
    );

    core_b
        .workspace
        .create_chat("chat-actions", Some("space-actions"), None, None, None)
        .expect("Action chat on B");
    let run = client
        .call(
            methods::RUN_PROJECT_ACTION,
            serde_json::json!({
                "spaceId": "space-actions",
                "chatId": "chat-actions",
                "actionId": action_id,
                "cols": 80,
                "rows": 24,
                "targetDeviceId": "device-b",
            }),
        )
        .await
        .expect("run remote Action");
    let action_terminal = run["terminal"]["id"]
        .as_str()
        .expect("Action terminal id")
        .to_string();
    let mut action_stream = client
        .subscribe(
            methods::SUBSCRIBE_TERMINAL,
            serde_json::json!({
                "terminalId": action_terminal,
                "targetDeviceId": "device-b",
            }),
        )
        .await
        .expect("subscribe remote Action");
    let deadline = tokio::time::Instant::now() + Duration::from_secs(10);
    loop {
        let item = tokio::time::timeout_at(deadline, action_stream.recv())
            .await
            .expect("remote Action output before timeout")
            .expect("Action stream alive");
        if item["type"] == "data" {
            let output = BASE64
                .decode(item["data"].as_str().expect("Action data"))
                .expect("Action base64");
            if String::from_utf8_lossy(&output).contains("remote-action")
                && project_root.join("action-marker").exists()
            {
                break;
            }
        }
    }
    assert_eq!(
        std::fs::read_to_string(project_root.join("action-marker")).expect("marker on B"),
        "remote-action\n"
    );
    assert!(
        !dirs.path().join("a").join("action-marker").exists(),
        "remote execution must not fall back to A's filesystem"
    );
    client
        .call(
            methods::CLOSE_TERMINAL,
            serde_json::json!({
                "terminalId": action_terminal,
                "targetDeviceId": "device-b",
            }),
        )
        .await
        .expect("close remote Action terminal");

    // New worktree setup runs entirely on B and returns an already-open PTY.
    // Subscribe after a delay to prove the early output is recovered by replay.
    let setup_outcome = client
        .call(
            methods::CREATE_WORKTREE,
            serde_json::json!({
                "repoPath": project_root,
                "branch": "main",
                "spaceId": "space-actions",
                "targetDeviceId": "device-b",
            }),
        )
        .await
        .expect("create remote worktree with setup");
    assert!(setup_outcome.get("setupError").is_none());
    let setup_terminal = setup_outcome["setupAction"]["terminal"]["id"]
        .as_str()
        .expect("remote setup terminal")
        .to_string();
    let setup_worktree = std::path::PathBuf::from(
        setup_outcome["path"]
            .as_str()
            .expect("remote setup worktree"),
    );
    tokio::time::sleep(Duration::from_millis(250)).await;
    let mut setup_stream = client
        .subscribe(
            methods::SUBSCRIBE_TERMINAL,
            serde_json::json!({
                "terminalId": setup_terminal,
                "targetDeviceId": "device-b",
            }),
        )
        .await
        .expect("subscribe remote setup replay");
    let deadline = tokio::time::Instant::now() + Duration::from_secs(10);
    loop {
        let item = tokio::time::timeout_at(deadline, setup_stream.recv())
            .await
            .expect("remote setup replay before timeout")
            .expect("setup stream alive");
        if item["type"] == "data" {
            let output = BASE64
                .decode(item["data"].as_str().expect("setup data"))
                .expect("setup base64");
            if String::from_utf8_lossy(&output).contains("remote-action")
                && setup_worktree.join("setup-marker").exists()
            {
                break;
            }
        }
    }
    let canonical_project = std::fs::canonicalize(&project_root).expect("canonical B project");
    let canonical_worktree = std::fs::canonicalize(&setup_worktree).expect("canonical B worktree");
    let setup_marker =
        std::fs::read_to_string(setup_worktree.join("setup-marker")).expect("setup marker on B");
    assert!(setup_marker.contains(&format!("ROOT={}", canonical_project.display())));
    assert!(setup_marker.contains(&format!("WT={}", canonical_worktree.display())));
    assert!(setup_marker.contains(&format!("CWD={}", canonical_worktree.display())));
    assert!(!dirs.path().join("a").join("setup-marker").exists());
    client
        .call(
            methods::CLOSE_TERMINAL,
            serde_json::json!({
                "terminalId": setup_terminal,
                "targetDeviceId": "device-b",
            }),
        )
        .await
        .expect("close remote setup terminal");
    client
        .call(
            methods::DELETE_WORKTREE,
            serde_json::json!({
                "repoPath": project_root,
                "worktreePath": setup_worktree,
                "targetDeviceId": "device-b",
            }),
        )
        .await
        .expect("delete remote setup worktree");

    let deleted = client
        .call(
            methods::DELETE_PROJECT_ACTION,
            serde_json::json!({
                "spaceId": "space-actions",
                "actionId": action_id,
                "targetDeviceId": "device-b",
            }),
        )
        .await
        .expect("delete remote Action");
    assert!(deleted["actions"].as_array().unwrap().is_empty());

    let moved_root = dirs.path().join("project-moved-on-b");
    std::fs::create_dir_all(&moved_root).expect("moved project root");
    let mut moved_space = core_b
        .workspace
        .space("space-actions")
        .expect("read space")
        .expect("space exists");
    moved_space.path = moved_root.to_string_lossy().to_string();
    core_b
        .workspace
        .import_space_row(&moved_space)
        .expect("replace space root");
    let changed_root = client
        .call(
            methods::LIST_PROJECT_ACTIONS,
            serde_json::json!({
                "spaceId": "space-actions",
                "targetDeviceId": "device-b",
            }),
        )
        .await
        .expect_err("changed project root rejected by B");
    assert!(
        changed_root
            .to_string()
            .contains("identity no longer matches")
    );

    let missing = client
        .call(
            methods::LIST_PROJECT_ACTIONS,
            serde_json::json!({
                "spaceId": "missing",
                "targetDeviceId": "device-b",
            }),
        )
        .await
        .expect_err("missing space rejected by B");
    assert!(missing.to_string().contains("Project space not found"));
    core_b
        .workspace
        .create_space(
            "space-wrong-owner",
            "device-a",
            &project_root.to_string_lossy(),
            None,
            true,
        )
        .expect("foreign-owned row on B");
    let wrong_owner = client
        .call(
            methods::LIST_PROJECT_ACTIONS,
            serde_json::json!({
                "spaceId": "space-wrong-owner",
                "targetDeviceId": "device-b",
            }),
        )
        .await
        .expect_err("foreign-owned space rejected by B");
    assert!(
        wrong_owner
            .to_string()
            .contains("belongs to another device")
    );

    core_a.shutdown().await;
    core_b.shutdown().await;
}

/// M5: terminals are device-addressable — OpenTerminal/WriteTerminal forward as
/// unary calls and SubscribeTerminal proxies its stream through the relay.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn terminal_stream_proxies_over_the_relay() {
    use base64::Engine as _;
    use base64::engine::general_purpose::STANDARD as BASE64;

    let (relay_url, _relay) = fake_device_room().await;
    let dirs = tempfile::tempdir().expect("tempdir");
    let cwd = dirs.path().join("work");
    std::fs::create_dir_all(&cwd).expect("cwd");

    // Engine B hosts its device room; its chat row (via its space) pins the
    // terminal cwd.
    let core_b = assemble(&dirs.path().join("b"), "device-b");
    core_b
        .workspace
        .create_space(
            "space-term",
            "device-b",
            &cwd.to_string_lossy(),
            None,
            false,
        )
        .expect("space row on B");
    core_b
        .workspace
        .create_chat("chat-term", Some("space-term"), None, None, None)
        .expect("chat row on B");
    let _host = core_b.start_host_relay(&relay_url);

    let core_a = assemble(&dirs.path().join("a"), "device-a");
    let mut link_config =
        LinkCacheConfig::new(relay_url.clone(), Arc::new(StaticToken("test-user".into())));
    link_config.probe_timeout = Duration::from_secs(5);
    core_a.set_links(LinkCache::new(link_config));
    let client = mast_rpc::memory_client(core_a.rpc_service());

    // OpenTerminal forwards to B once the relay session is up.
    let deadline = tokio::time::Instant::now() + Duration::from_secs(15);
    let session = loop {
        match client
            .call(
                methods::OPEN_TERMINAL,
                serde_json::json!({
                    "chatId": "chat-term",
                    "cols": 80,
                    "rows": 24,
                    "targetDeviceId": "device-b",
                }),
            )
            .await
        {
            Ok(session) => break session,
            Err(err) => {
                assert!(
                    tokio::time::Instant::now() < deadline,
                    "relay never came up: {err}"
                );
                tokio::time::sleep(Duration::from_millis(200)).await;
            }
        }
    };
    let terminal_id = session["id"].as_str().expect("terminal id").to_string();
    assert_eq!(
        session["cwd"].as_str(),
        Some(&*cwd.to_string_lossy()),
        "cwd from B's chat row"
    );

    // SubscribeTerminal: the stream is proxied item-by-item through the relay.
    let mut stream = client
        .subscribe(
            methods::SUBSCRIBE_TERMINAL,
            serde_json::json!({ "terminalId": terminal_id, "targetDeviceId": "device-b" }),
        )
        .await
        .expect("remote subscribe");
    client
        .call(
            methods::WRITE_TERMINAL,
            serde_json::json!({
                "terminalId": terminal_id,
                "data": BASE64.encode("echo r3lay-$((20+2))\n"),
                "targetDeviceId": "device-b",
            }),
        )
        .await
        .expect("remote write");
    let deadline = tokio::time::Instant::now() + Duration::from_secs(15);
    let mut transcript = Vec::new();
    loop {
        let item = tokio::time::timeout_at(deadline, stream.recv())
            .await
            .expect("proxied terminal output before timeout")
            .expect("stream alive");
        if item["type"] == "data" {
            let bytes = BASE64
                .decode(item["data"].as_str().expect("data"))
                .expect("valid base64");
            transcript.extend(bytes);
        }
        if String::from_utf8_lossy(&transcript).contains("r3lay-22") {
            break;
        }
    }

    client
        .call(
            methods::CLOSE_TERMINAL,
            serde_json::json!({ "terminalId": terminal_id, "targetDeviceId": "device-b" }),
        )
        .await
        .expect("remote close");

    core_a.shutdown().await;
    core_b.shutdown().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn workspace_file_surface_proxies_over_the_relay() {
    let (relay_url, _relay) = fake_device_room().await;
    let dirs = tempfile::tempdir().expect("tempdir");
    let repo_b = dirs.path().join("repo-b");
    init_workspace_repo(&repo_b).await;

    let core_b = assemble(&dirs.path().join("b-files"), "device-b");
    core_b
        .workspace
        .create_space(
            "space-files",
            "device-b",
            &repo_b.to_string_lossy(),
            None,
            true,
        )
        .expect("space on B");
    core_b
        .workspace
        .create_chat("chat-files", Some("space-files"), None, None, None)
        .expect("chat on B");
    let _host = core_b.start_host_relay(&relay_url);

    let core_a = assemble(&dirs.path().join("a-files"), "device-a");
    let mut link_config =
        LinkCacheConfig::new(relay_url, Arc::new(StaticToken("test-user".into())));
    link_config.probe_timeout = Duration::from_secs(5);
    core_a.set_links(LinkCache::new(link_config));
    let client = mast_rpc::memory_client(core_a.rpc_service());

    let deadline = tokio::time::Instant::now() + Duration::from_secs(15);
    let listing = loop {
        match client
            .call(
                methods::LIST_WORKSPACE_DIRECTORY,
                serde_json::json!({
                    "chatId": "chat-files",
                    "targetDeviceId": "device-b",
                }),
            )
            .await
        {
            Ok(value) => break value,
            Err(error) => {
                assert!(
                    tokio::time::Instant::now() < deadline,
                    "relay never came up: {error}"
                );
                tokio::time::sleep(Duration::from_millis(200)).await;
            }
        }
    };
    assert!(
        listing["entries"]
            .as_array()
            .is_some_and(|entries| { entries.iter().any(|entry| entry["path"] == "src") })
    );

    let matches = client
        .call(
            methods::SEARCH_WORKSPACE_FILES,
            serde_json::json!({
                "chatId": "chat-files",
                "query": "remote",
                "targetDeviceId": "device-b",
            }),
        )
        .await
        .expect("remote search");
    assert_eq!(matches[0]["path"], "src/remote.rs");

    let read = client
        .call(
            methods::READ_WORKSPACE_FILE,
            serde_json::json!({
                "chatId": "chat-files",
                "path": "src/remote.rs",
                "targetDeviceId": "device-b",
            }),
        )
        .await
        .expect("remote read");
    assert!(
        read["text"]
            .as_str()
            .is_some_and(|text| text.contains("REMOTE"))
    );
    let hash = read["contentHash"].as_str().expect("content hash");
    let svg = r#"<svg xmlns="http://www.w3.org/2000/svg" width="20" height="20"><rect width="20" height="20"/></svg>"#;
    std::fs::write(repo_b.join("remote-image.svg"), svg).unwrap();
    let image = client
        .call(
            methods::READ_WORKSPACE_IMAGE,
            serde_json::json!({
                "chatId": "chat-files", "path": "remote-image.svg", "targetDeviceId": "device-b",
                "expectedCheckoutId": read["checkoutId"], "offset": 0,
            }),
        )
        .await
        .expect("remote workspace image");
    assert_eq!(image["mimeType"], "image/svg+xml");
    assert_eq!(image["size"], svg.len());
    assert_eq!(image["done"], true);
    assert!(client.call(methods::READ_WORKSPACE_IMAGE, serde_json::json!({
        "chatId": "chat-files", "path": "remote-image.svg", "targetDeviceId": "device-b",
        "expectedCheckoutId": "wrong-checkout", "offset": 0,
    })).await.is_err());

    // The caller has no workspace for this chat: only the owner can read it.
    assert!(
        client
            .call(
                methods::READ_WORKSPACE_IMAGE,
                serde_json::json!({
                    "chatId": "chat-files", "path": "remote-image.svg",
                    "expectedCheckoutId": read["checkoutId"], "offset": 0,
                })
            )
            .await
            .is_err()
    );

    let large_svg = format!(
        r#"<svg xmlns="http://www.w3.org/2000/svg" width="20" height="20"><!--{}--><rect width="20" height="20" fill="red"/></svg>"#,
        " ".repeat(mast_proto::WORKSPACE_IMAGE_CHUNK_BYTES)
    );
    std::fs::write(repo_b.join("remote-image.svg"), &large_svg).unwrap();
    let image_request = serde_json::json!({
        "chatId": "chat-files", "path": "remote-image.svg", "targetDeviceId": "device-b",
        "expectedCheckoutId": read["checkoutId"], "offset": 0,
    });
    let first = client
        .call(methods::READ_WORKSPACE_IMAGE, image_request.clone())
        .await
        .unwrap();
    assert_eq!(first["checkoutId"], read["checkoutId"]);
    assert_eq!(first["done"], false);
    let mut continuation = image_request;
    continuation["offset"] = first["nextOffset"].clone();
    continuation["expectedContentHash"] = first["contentHash"].clone();
    let last = client
        .call(methods::READ_WORKSPACE_IMAGE, continuation.clone())
        .await
        .unwrap();
    assert_eq!(last["contentHash"], first["contentHash"]);
    assert_eq!(last["done"], true);
    {
        use base64::Engine as _;
        let mut bytes = base64::engine::general_purpose::STANDARD
            .decode(first["data"].as_str().unwrap())
            .unwrap();
        bytes.extend(
            base64::engine::general_purpose::STANDARD
                .decode(last["data"].as_str().unwrap())
                .unwrap(),
        );
        assert_eq!(bytes, large_svg.as_bytes());
    }
    // Same length, different content: a continuation from the old generation
    // must fail on the owning device, even though the routing is still valid.
    std::fs::write(
        repo_b.join("remote-image.svg"),
        large_svg.replace("red", "tan"),
    )
    .unwrap();
    assert!(
        client
            .call(methods::READ_WORKSPACE_IMAGE, continuation.clone())
            .await
            .is_err()
    );
    continuation["expectedCheckoutId"] = "obsolete-checkout".into();
    assert!(
        client
            .call(methods::READ_WORKSPACE_IMAGE, continuation)
            .await
            .is_err()
    );

    let written = client
        .call(
            methods::WRITE_WORKSPACE_FILE,
            serde_json::json!({
                "chatId": "chat-files",
                "path": "src/remote.rs",
                "text": "pub const REMOTE: bool = false;\n",
                "expectedCheckoutId": read["checkoutId"],
                "expectedContentHash": hash,
                "encoding": "utf8",
                "lineEnding": "lf",
                "targetDeviceId": "device-b",
            }),
        )
        .await
        .expect("remote write");
    assert_eq!(written["status"], "written");
    assert!(
        std::fs::read_to_string(repo_b.join("src/remote.rs"))
            .unwrap()
            .contains("false")
    );

    let mut stream = client
        .subscribe(
            methods::WATCH_WORKSPACE_FILES,
            serde_json::json!({
                "chatId": "chat-files",
                "targetDeviceId": "device-b",
            }),
        )
        .await
        .expect("remote watch");
    let baseline = tokio::time::timeout(Duration::from_secs(5), stream.recv())
        .await
        .expect("baseline timeout")
        .expect("watch alive");
    assert_eq!(baseline["resyncRequired"], true);
    std::fs::write(repo_b.join("remote-created.txt"), "created\n").expect("external write on B");
    let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
    loop {
        let item = tokio::time::timeout_at(deadline, stream.recv())
            .await
            .expect("remote watch timeout")
            .expect("remote watch alive");
        if item["changes"].as_array().is_some_and(|changes| {
            changes
                .iter()
                .any(|change| change["path"] == "remote-created.txt")
        }) {
            break;
        }
    }
    drop(stream);

    core_a.shutdown().await;
    core_b.shutdown().await;
}

#[tokio::test]
async fn remote_target_without_links_fails_clearly() {
    let dirs = tempfile::tempdir().expect("tempdir");
    let core = assemble(&dirs.path().join("solo"), "device-solo");
    let client = mast_rpc::memory_client(core.rpc_service());
    for (method, params) in [
        (
            methods::LIST_PROJECT_ACTIONS,
            serde_json::json!({
                "spaceId": "remote-space",
                "targetDeviceId": "device-elsewhere",
            }),
        ),
        (
            methods::UPSERT_PROJECT_ACTION,
            serde_json::json!({
                "spaceId": "remote-space",
                "action": { "name": "Build", "command": "make", "icon": "build" },
                "targetDeviceId": "device-elsewhere",
            }),
        ),
        (
            methods::RUN_PROJECT_ACTION,
            serde_json::json!({
                "spaceId": "remote-space",
                "chatId": "remote-chat",
                "actionId": "build",
                "cols": 80,
                "rows": 24,
                "targetDeviceId": "device-elsewhere",
            }),
        ),
    ] {
        let err = client
            .call(method, params)
            .await
            .expect_err("offline Action forward must fail");
        assert!(
            err.to_string().contains("remote routing unavailable"),
            "{method}: {err}"
        );
    }
    let mut offline_stream = client
        .subscribe(
            methods::SUBSCRIBE_TERMINAL,
            serde_json::json!({
                "terminalId": "remote-terminal",
                "targetDeviceId": "device-elsewhere",
            }),
        )
        .await
        .expect("stream request is accepted before the server reports routing failure");
    assert!(
        tokio::time::timeout(Duration::from_secs(1), offline_stream.recv())
            .await
            .expect("offline stream closes promptly")
            .is_none(),
        "offline subscribe must not produce local terminal output"
    );
    let err = client
        .call(
            methods::LIST_WORKSPACE_DIRECTORY,
            serde_json::json!({
                "chatId": "missing-local-chat",
                "targetDeviceId": "device-elsewhere",
            }),
        )
        .await
        .expect_err("workspace call must not fall back locally");
    assert!(
        err.to_string().contains("remote routing unavailable"),
        "got: {err}"
    );
    core.shutdown().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn queue_watch_and_single_consumption_route_to_the_remote_chat_host() {
    let (relay_url, _relay) = fake_device_room().await;
    let dirs = tempfile::tempdir().expect("tempdir");

    // Seed B's session doc while the workspace temporarily names A as host.
    // That keeps B's automatic drain from consuming the fixture before the
    // remote client has subscribed to it.
    let core_b = assemble(&dirs.path().join("b"), "device-b");
    core_b
        .workspace
        .create_chat("chat-queue-remote", None, Some("device-a"), None, None)
        .expect("create remote queue chat");
    core_b
        .workspace
        .rename_chat("chat-queue-remote", "Pre-titled")
        .expect("avoid auto-title run");
    let first_id = core_b
        .doc_host
        .queue_message_with_behavior(
            "chat-queue-remote",
            "first from the shared queue",
            Vec::new(),
            true,
        )
        .expect("seed held queue row");
    let _host = core_b.start_host_relay(&relay_url);

    let core_a = assemble(&dirs.path().join("a"), "device-a");
    let mut link_config =
        LinkCacheConfig::new(relay_url, Arc::new(StaticToken("test-user".into())));
    link_config.probe_timeout = Duration::from_secs(5);
    core_a.set_links(LinkCache::new(link_config));
    let remote_client = mast_rpc::memory_client(core_a.rpc_service());
    let local_client = mast_rpc::memory_client(core_b.rpc_service());

    // The opening stream frame is the authoritative whole-list snapshot a
    // remote Desktop/iOS client uses to repair or initialize its queue.
    let deadline = tokio::time::Instant::now() + Duration::from_secs(15);
    let mut queue_stream = loop {
        match remote_client
            .subscribe_checked(
                methods::WATCH_QUEUE,
                serde_json::json!({
                    "chatId": "chat-queue-remote",
                    "targetDeviceId": "device-b",
                }),
            )
            .await
        {
            Ok(stream) => break stream,
            Err(error) => {
                assert!(
                    tokio::time::Instant::now() < deadline,
                    "relay never came up: {error}"
                );
                tokio::time::sleep(Duration::from_millis(200)).await;
            }
        }
    };
    let initial = tokio::time::timeout(Duration::from_secs(5), queue_stream.recv())
        .await
        .expect("remote queue frame before timeout")
        .expect("remote queue stream alive");
    assert_eq!(initial["items"][0]["id"], first_id);
    assert_eq!(initial["items"][0]["holdForTurnEnd"], true);

    // Re-home the chat to B without touching the session doc, then execute the
    // row explicitly through A. Only B may take it or run the harness.
    core_b
        .workspace
        .set_chat_host("chat-queue-remote", "device-b")
        .expect("re-home chat to B");
    let sent = remote_client
        .call(
            methods::SEND_QUEUED_MESSAGE_NOW,
            serde_json::json!({
                "chatId": "chat-queue-remote",
                "id": first_id,
                "targetDeviceId": "device-b",
            }),
        )
        .await
        .expect("remote send-now reaches B");
    assert_eq!(sent["sent"], true);
    assert!(
        core_b
            .doc_host
            .open("chat-queue-remote")
            .expect("B chat")
            .doc()
            .read_queue()
            .expect("B queue")
            .is_empty()
    );
    assert!(
        core_a
            .doc_host
            .open("chat-queue-remote")
            .expect("A chat")
            .doc()
            .read_entries()
            .expect("A transcript")
            .is_empty(),
        "the forwarding engine must not execute the queued prompt"
    );

    // Two clients racing the same synchronized row still produce exactly one
    // consumer. The loser gets `sent: false` and can reconcile its projection.
    core_b
        .workspace
        .set_chat_host("chat-queue-remote", "device-a")
        .expect("pause B drain");
    let second_id = core_b
        .doc_host
        .queue_message_with_behavior("chat-queue-remote", "consume me once", Vec::new(), true)
        .expect("seed contested row");
    // Let the doc-change drain observe the temporary non-host assignment
    // before flipping the workspace row back. Otherwise the scheduler can
    // process the queue commit only after the flip and legitimately drain it.
    tokio::time::sleep(Duration::from_millis(100)).await;
    assert_eq!(
        core_b
            .doc_host
            .open("chat-queue-remote")
            .expect("B chat")
            .doc()
            .read_queue()
            .expect("contested queue")
            .len(),
        1
    );
    core_b
        .workspace
        .set_chat_host("chat-queue-remote", "device-b")
        .expect("restore B host");
    let remote_params = serde_json::json!({
        "chatId": "chat-queue-remote",
        "id": second_id,
        "targetDeviceId": "device-b",
    });
    let local_params = serde_json::json!({
        "chatId": "chat-queue-remote",
        "id": second_id,
    });
    let (remote_result, local_result) = tokio::join!(
        remote_client.call(methods::SEND_QUEUED_MESSAGE_NOW, remote_params),
        local_client.call(methods::SEND_QUEUED_MESSAGE_NOW, local_params),
    );
    let acknowledgements = [
        remote_result.expect("remote contender")["sent"] == true,
        local_result.expect("local contender")["sent"] == true,
    ];
    assert_eq!(
        acknowledgements.into_iter().filter(|sent| *sent).count(),
        1,
        "the host must atomically take a queue row once"
    );

    core_a.shutdown().await;
    core_b.shutdown().await;
}

#[tokio::test]
async fn documentation_inventory_requires_owner_capability_before_forwarding() {
    let dirs = tempfile::tempdir().unwrap();
    let origin = assemble(&dirs.path().join("origin"), "device-a");
    let owner = assemble(&dirs.path().join("owner"), "device-b");
    let mut device = owner.workspace.read_devices().unwrap().into_iter()
        .find(|device| device.id == "device-b").unwrap();
    assert!(device.supports(mast_proto::capabilities::PROJECT_DOCUMENT_INVENTORY_V1));
    device.capabilities.clear();
    origin.workspace.upsert_device_row(&device);
    let client = mast_rpc::memory_client(origin.rpc_service());
    let params = serde_json::json!({"spaceId":"s", "projectId":"p", "targetDeviceId":"device-b", "scan":true});
    let error = client.call(methods::PROJECT_DOCUMENT_INVENTORY, params.clone()).await.unwrap_err();
    assert!(error.to_string().contains("Update Mast on the project owner device"), "{error}");
    device.capabilities.push(mast_proto::capabilities::PROJECT_DOCUMENT_INVENTORY_V1.into());
    origin.workspace.upsert_device_row(&device);
    let error = client.call(methods::PROJECT_DOCUMENT_INVENTORY, params).await.unwrap_err();
    assert!(!error.to_string().contains("Update Mast on the project owner device"), "{error}");
    origin.shutdown().await;
    owner.shutdown().await;
}

#[tokio::test]
async fn non_owner_forwards_recommendations_to_the_owner() {
    let (relay_url, _relay) = fake_device_room().await;
    let dirs = tempfile::tempdir().unwrap();
    let cwd = dirs.path().join("space-cwd");
    std::fs::create_dir_all(&cwd).unwrap();
    let core_b = assemble(&dirs.path().join("b"), "device-b");
    core_b
        .workspace
        .create_space("rec-space", "device-b", cwd.to_str().unwrap(), None, false)
        .unwrap();
    let _host = core_b.start_host_relay(&relay_url);
    let core_a = assemble(&dirs.path().join("a"), "device-a");
    let mut link_config =
        LinkCacheConfig::new(relay_url.clone(), Arc::new(StaticToken("test-user".into())));
    link_config.probe_timeout = Duration::from_secs(5);
    core_a.set_links(LinkCache::new(link_config));
    let client = mast_rpc::memory_client(core_a.rpc_service());
    let params = serde_json::json!({"spaceId": "rec-space", "targetDeviceId": "device-b"});

    let deadline = tokio::time::Instant::now() + Duration::from_secs(15);
    let reply = loop {
        match client
            .call(methods::GET_MODEL_RECOMMENDATIONS, params.clone())
            .await
        {
            Ok(value) => break value,
            Err(err) => {
                assert!(
                    tokio::time::Instant::now() < deadline,
                    "relay never came up: {err}"
                );
                tokio::time::sleep(Duration::from_millis(200)).await;
            }
        }
    };
    assert_eq!(
        reply["ledgerAvailable"], true,
        "the owner's ledger answered: {reply}"
    );
    assert!(reply["recommendations"].is_array());

    // The same call without a target reads the caller's own store, which has no such Space.
    let local = client
        .call(
            methods::GET_MODEL_RECOMMENDATIONS,
            serde_json::json!({"spaceId": "rec-space"}),
        )
        .await
        .unwrap_err();
    assert!(
        local.to_string().contains("bad params: Space not found"),
        "an unknown Space is a bad parameter: {local}"
    );

    // A made-up method is rejected locally as `unknown method` and never reaches the owner, so this
    // does not cover an older owner that lacks the method. No old builds run, so that case is waived.
    let unknown = client
        .call("GetModelRecommendationsFromTheFuture", params.clone())
        .await
        .unwrap_err();
    assert!(unknown.to_string().contains("unknown method"), "{unknown}");

    core_a.shutdown().await;
    core_b.shutdown().await;
}

/// F14: the Mast Manager is device-local. Another device that has the same
/// chat row sees no designation; it lives only in this device's data dir.
#[tokio::test]
async fn mast_manager_designation_not_synced() {
    let dirs = tempfile::tempdir().unwrap();
    let cwd = dirs.path().join("work");
    std::fs::create_dir_all(&cwd).unwrap();
    let a_dir = dirs.path().join("a");
    let a = assemble(&a_dir, "device-a");
    let b = assemble(&dirs.path().join("b"), "device-b");
    a.workspace
        .create_space("space", "device-a", cwd.to_str().unwrap(), None, false)
        .unwrap();
    a.workspace
        .create_chat("manager", Some("space"), None, None, None)
        .unwrap();
    let client_a = mast_rpc::memory_client(a.rpc_service());
    let set = client_a
        .call(methods::SET_MAST_MANAGER, serde_json::json!({ "chatId": "manager" }))
        .await
        .unwrap();
    assert_eq!(set["assistant"]["chatId"], "manager");

    for chat in a.workspace.read_chats().unwrap() {
        b.workspace.import_chat_row(&chat).unwrap();
    }
    let client_b = mast_rpc::memory_client(b.rpc_service());
    let seen = client_b
        .call(methods::GET_MAST_MANAGER, serde_json::json!({}))
        .await
        .unwrap();
    assert!(seen.get("assistant").is_none(), "{seen}");
    assert_eq!(seen["enabled"], false);
    let stored = std::fs::read_to_string(a_dir.join("personal-assistant.json")).unwrap();
    assert!(stored.contains("\"manager\""), "{stored}");
    a.shutdown().await;
    b.shutdown().await;
}
