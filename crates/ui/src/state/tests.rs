use super::*;
use chrono::TimeDelta;
use gpui::AppContext;
use mast_engine::{EngineCore, default_registry};
// `SessionStatus` is only needed to build the fixtures below — the module
// itself derives everything through `mast_proto::view`.
use mast_proto::{SessionStatus, UserProfile};

/// A localhost port that was just free (bind :0, read, drop).
async fn free_port() -> u16 {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    listener.local_addr().unwrap().port()
}

struct LegacyIdentityRpc;

#[async_trait]
impl RpcService for LegacyIdentityRpc {
    async fn handle(&self, method: &str, _params: serde_json::Value) -> Result<RpcReply, RpcError> {
        match method {
            methods::LOCAL_DEVICE => {
                RpcReply::value(&serde_json::json!({ "deviceId": "legacy-device" }))
            }
            other => Err(RpcError::UnknownMethod(other.into())),
        }
    }
}

struct DeferredIdentityRpc {
    engine_info: EngineInfo,
    state: tokio::sync::watch::Receiver<DeferredEngineState>,
}

#[async_trait]
impl RpcService for DeferredIdentityRpc {
    async fn handle(&self, method: &str, _params: serde_json::Value) -> Result<RpcReply, RpcError> {
        match method {
            methods::ENGINE_INFO => RpcReply::value(&self.engine_info),
            methods::ENGINE_READY => {
                let mut state = self.state.clone();
                wait_for_deferred_engine(&mut state)
                    .await
                    .map_err(RpcError::Failed)?;
                RpcReply::value(&serde_json::json!({ "ready": true }))
            }
            other => Err(RpcError::UnknownMethod(other.into())),
        }
    }
}

#[tokio::test]
async fn legacy_daemon_identity_falls_back_to_synced_scope() {
    let client = memory_client(Arc::new(LegacyIdentityRpc));

    let info = query_engine_info(&client).await.unwrap();

    assert_eq!(info.device_id, "legacy-device");
    assert_eq!(info.workspace_scope, WorkspaceScope::Synced);
    assert_eq!(
        gate_phase(
            &ConnectionStatus::Ready,
            Some(info.workspace_scope),
            Some(&AuthState::SignedOut),
        ),
        GatePhase::SignIn
    );
}

#[tokio::test]
async fn remote_viewport_treats_legacy_daemon_as_ready() {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    let server = tokio::spawn(mast_rpc::serve_ws_listener(
        listener,
        Arc::new(LegacyIdentityRpc),
    ));
    let dir = tempfile::tempdir().unwrap();
    let handle = EngineHandle::bootstrap(EngineBootConfig {
        data_dir: dir.path().to_path_buf(),
        ipc_port: port,
        edge_url: "http://127.0.0.1:1".into(),
        edge_token: None,
        org_id: None,
        workos_client_id: None,
        default_harness: HarnessId::Mock,
    })
    .await
    .expect("legacy daemon remains attachable");

    let mut deferred = handle
        .deferred_state()
        .expect("remote viewport tracks readiness");
    tokio::time::timeout(
        std::time::Duration::from_secs(1),
        wait_for_deferred_engine(&mut deferred),
    )
    .await
    .expect("legacy readiness fallback completes")
    .expect("unknown EngineReady means the old daemon is assembled");

    handle.shutdown().await;
    server.abort();
}

#[tokio::test]
async fn bootstrap_embeds_engine_when_port_is_free() {
    let dir = tempfile::tempdir().unwrap();
    let handle = EngineHandle::bootstrap(EngineBootConfig {
        data_dir: dir.path().to_path_buf(),
        ipc_port: free_port().await,
        edge_url: "http://127.0.0.1:1".into(),
        edge_token: None, // offline
        org_id: None,
        workos_client_id: None,
        default_harness: HarnessId::Mock,
    })
    .await
    .unwrap();
    assert_eq!(handle.mode(), EngineMode::InProcess);
    assert!(matches!(
        handle
            .deferred_state()
            .expect("embedded lifecycle")
            .borrow()
            .clone(),
        DeferredEngineState::Ready
    ));
    // Same protocol over the in-memory transport: a real engine answers.
    let harnesses = handle
        .client()
        .call(methods::LIST_HARNESSES, serde_json::json!({}))
        .await
        .unwrap();
    assert!(harnesses.as_array().is_some_and(|h| !h.is_empty()));
    handle.shutdown().await;
}

/// One failed bootstrap on a fresh data dir and port. Returns whether the IPC listener was released.
/// `Ok(true)`: the failed bootstrap released the port. `Ok(false)`: a listener of uncertain
/// ownership held the port, so retry. `Err`: assembly did not fail as expected or the failed
/// engine still answers on the port.
async fn failed_bootstrap_releases_its_listener(port: u16) -> Result<bool, String> {
    let dir = tempfile::tempdir().unwrap();
    mast_engine::EngineProfile::local(dir.path()).unwrap();
    std::fs::create_dir(dir.path().join("profiles")).unwrap();
    std::fs::write(dir.path().join("profiles/local"), b"not a directory").unwrap();
    let boot = EngineHandle::bootstrap(EngineBootConfig {
        data_dir: dir.path().to_path_buf(),
        ipc_port: port,
        edge_url: "http://127.0.0.1:1".into(),
        edge_token: None,
        org_id: None,
        workos_client_id: Some("client_test".into()),
        default_harness: HarnessId::Mock,
    });
    let error = match tokio::time::timeout(std::time::Duration::from_secs(10), boot)
        .await
        .map_err(|_| "bootstrap attempt timed out".to_string())?
    {
        Ok(handle) => {
            let attached_elsewhere = matches!(handle.mode(), EngineMode::Remote { .. });
            handle.shutdown().await;
            if attached_elsewhere {
                return Ok(false);
            }
            return Err("a corrupt local store produced an embedded engine handle".into());
        }
        Err(error) => error,
    };
    let ours = std::fs::read_to_string(dir.path().join("device-id"))
        .map_err(|_| format!("bootstrap failed before publishing its identity: {error:#}"))?;

    match tokio::time::timeout(
        std::time::Duration::from_secs(2),
        tokio::net::TcpStream::connect(("127.0.0.1", port)),
    )
    .await
    {
        Ok(Err(err)) if err.kind() == std::io::ErrorKind::ConnectionRefused => return Ok(true),
        Ok(Ok(_)) => {}
        _ => return Ok(false),
    }
    // The port is no longer ours alone: `free_port` closed it before bootstrap, and any test or
    // process binding an ephemeral port may have taken it since. Only a listener that answers
    // with this data dir's device id is the one the failed bootstrap left behind.
    let answered = probe_listener_identity(port).await;
    match answered {
        Some(id) if id == ours.trim() => Err(format!("port {port} still serves the failed engine")),
        _ => Ok(false),
    }
}

// Give the test's post-failure probe a deadline even when a foreign listener
// completes the handshake and keeps the identity call open.
async fn probe_listener_identity(port: u16) -> Option<String> {
    tokio::time::timeout(std::time::Duration::from_secs(2), async {
        let client = connect_ws(&format!("ws://127.0.0.1:{port}")).await.ok()?;
        query_engine_info(&client).await.ok().map(|info| info.device_id)
    })
    .await
    .ok()
    .flatten()
}

#[tokio::test]
async fn bootstrap_reports_local_assembly_failure_before_returning_a_handle() {
    // A real leak is deterministic and always identifies as the failed engine, so it fails on the
    // first attempt. A foreign listener on the reused port is random: try again on a new port.
    for _ in 0..8 {
        match failed_bootstrap_releases_its_listener(free_port().await).await {
            Ok(true) => return,
            Ok(false) => continue,
            Err(error) => panic!("failed bootstrap must release the IPC listener: {error}"),
        }
    }
    panic!("every attempt found its port taken by another listener");
}

#[tokio::test]
async fn bootstrap_failure_regression_retries_when_a_daemon_claims_the_port_first() {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    let server = tokio::spawn(mast_rpc::serve_ws_listener(
        listener,
        Arc::new(LegacyIdentityRpc),
    ));

    let attempt = failed_bootstrap_releases_its_listener(port).await;
    server.abort();
    assert_eq!(attempt, Ok(false));
}

const SLOW_DAEMON_ID: &str = "slow-daemon";

#[derive(Default)]
struct SlowIdentityRpc {
    observed: tokio::sync::Notify,
    release: tokio::sync::Notify,
}

#[async_trait]
impl RpcService for SlowIdentityRpc {
    async fn handle(&self, method: &str, _params: serde_json::Value) -> Result<RpcReply, RpcError> {
        match method {
            methods::ENGINE_INFO => {
                self.observed.notify_one();
                self.release.notified().await;
                RpcReply::value(&EngineInfo {
                    device_id: SLOW_DAEMON_ID.into(),
                    workspace_scope: WorkspaceScope::Local,
                    cursor_sdk_version: None,
                    capabilities: Vec::new(),
                })
            }
            methods::ENGINE_READY => RpcReply::value(&serde_json::json!({ "ready": true })),
            other => Err(RpcError::UnknownMethod(other.into())),
        }
    }
}

#[tokio::test]
async fn bootstrap_failure_probe_times_out_when_a_listener_never_answers_identity() {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    let service = Arc::new(SlowIdentityRpc::default());
    let server = tokio::spawn(mast_rpc::serve_ws_listener(listener, service.clone()));

    let result = tokio::time::timeout(std::time::Duration::from_secs(10), async {
        tokio::join!(probe_listener_identity(port), service.observed.notified())
    })
    .await;
    server.abort();
    let (identity, ()) =
        result.expect("the identity request must arrive and the test probe must time out");
    assert_eq!(identity, None);
}

#[tokio::test]
async fn bootstrap_waits_for_a_slow_daemon_without_starting_an_embedded_engine() {
    use std::time::Duration;

    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    let service = Arc::new(SlowIdentityRpc::default());
    let server = tokio::spawn(mast_rpc::serve_ws_listener(listener, service.clone()));
    let fixture = tempfile::tempdir().unwrap();
    let data_dir = fixture.path().join("unused-local-store");

    let result = tokio::time::timeout(Duration::from_secs(10), async {
        let boot = EngineHandle::bootstrap(EngineBootConfig {
            data_dir: data_dir.clone(),
            ipc_port: port,
            edge_url: "http://127.0.0.1:1".into(),
            edge_token: None,
            org_id: None,
            workos_client_id: None,
            default_harness: HarnessId::Mock,
        });
        tokio::pin!(boot);
        tokio::select! {
            _ = &mut boot => panic!("bootstrap returned before the daemon sent its identity"),
            () = async {
                service.observed.notified().await;
                // Start the delay only once the real WebSocket identity RPC arrives.
                tokio::time::sleep(Duration::from_millis(2250)).await;
            } => {}
        }
        assert!(
            !data_dir.exists(),
            "bootstrap opened the local path while awaiting the daemon identity"
        );
        service.release.notify_one();
        let handle = boot.await.expect("the daemon returned its identity");
        assert!(matches!(handle.mode(), EngineMode::Remote { .. }));
        assert_eq!(handle.engine_info().device_id, SLOW_DAEMON_ID);
        handle.shutdown().await;
        assert!(!data_dir.exists(), "remote attachment opened the local path");
    })
    .await;
    server.abort();
    result.expect("bootstrap must complete after the daemon sends its identity");
}

#[tokio::test]
async fn deferred_engine_failure_remains_observable_after_early_attach() {
    let (state_tx, mut state_rx) = tokio::sync::watch::channel(DeferredEngineState::Waiting);
    state_tx.send_replace(DeferredEngineState::Failed("store failed".into()));

    assert_eq!(
        wait_for_deferred_engine(&mut state_rx).await,
        Err("store failed".into())
    );
}

#[tokio::test]
async fn remote_viewport_observes_deferred_engine_failure() {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    let (state_tx, state_rx) = tokio::sync::watch::channel(DeferredEngineState::Waiting);
    let server = tokio::spawn(mast_rpc::serve_ws_listener(
        listener,
        Arc::new(DeferredIdentityRpc {
            engine_info: EngineInfo {
                device_id: "owner-device".into(),
                workspace_scope: WorkspaceScope::Local,
                cursor_sdk_version: None,
                capabilities: mast_proto::capabilities::current(),
            },
            state: state_rx,
        }),
    ));

    let dir = tempfile::tempdir().unwrap();
    let handle = EngineHandle::bootstrap(EngineBootConfig {
        data_dir: dir.path().to_path_buf(),
        ipc_port: port,
        edge_url: "http://127.0.0.1:1".into(),
        edge_token: None,
        org_id: None,
        workos_client_id: None,
        default_harness: HarnessId::Mock,
    })
    .await
    .expect("second viewport attaches over IPC");
    assert!(matches!(handle.mode(), EngineMode::Remote { .. }));

    let mut deferred = handle
        .deferred_state()
        .expect("remote viewport tracks engine readiness");
    state_tx.send_replace(DeferredEngineState::Failed("store failed".into()));
    assert_eq!(
        tokio::time::timeout(
            std::time::Duration::from_secs(1),
            wait_for_deferred_engine(&mut deferred),
        )
        .await
        .expect("remote readiness probe completes"),
        Err("store failed".into())
    );

    handle.shutdown().await;
    server.abort();
}

#[tokio::test]
async fn an_embedded_engine_serves_the_ipc_port_for_other_viewports() {
    // The whole point of embedding-and-serving: a second viewport (the
    // terminal app) can attach to this window's engine with no setup, no
    // separate daemon, and no launch ordering.
    let dir = tempfile::tempdir().unwrap();
    let port = free_port().await;
    let handle = EngineHandle::bootstrap(EngineBootConfig {
        data_dir: dir.path().to_path_buf(),
        ipc_port: port,
        edge_url: "http://127.0.0.1:1".into(),
        edge_token: None, // offline
        org_id: None,
        workos_client_id: None,
        default_harness: HarnessId::Mock,
    })
    .await
    .unwrap();
    assert_eq!(handle.mode(), EngineMode::InProcess);

    // Attach the way an external viewport would, and speak the same protocol.
    let attached = connect_ws(&format!("ws://127.0.0.1:{port}"))
        .await
        .expect("a second viewport must be able to attach");
    let harnesses = attached
        .call(methods::LIST_HARNESSES, serde_json::json!({}))
        .await
        .unwrap();
    assert!(harnesses.as_array().is_some_and(|h| !h.is_empty()));

    // Shutting the window down stops accepting, so the next viewport
    // starts its own engine rather than talking to closing stores.
    handle.shutdown().await;
    assert!(
        tokio::net::TcpStream::connect(("127.0.0.1", port))
            .await
            .is_err(),
        "the port must be released on shutdown"
    );
}

#[tokio::test]
async fn concurrent_bootstraps_elect_one_embedded_engine() {
    // Two viewports of one app booting at once (the Local-switch restart
    // path): both used to probe a closed port, both embedded, and one lost
    // the data-dir lock. The bootstrap gate must elect exactly one owner
    // and turn the other into a plain remote attach.
    let dir = tempfile::tempdir().unwrap();
    let port = free_port().await;
    let config = EngineBootConfig {
        data_dir: dir.path().to_path_buf(),
        ipc_port: port,
        edge_url: "http://127.0.0.1:1".into(),
        edge_token: None, // offline
        org_id: None,
        workos_client_id: None,
        default_harness: HarnessId::Mock,
    };
    let (a, b) = tokio::join!(
        EngineHandle::bootstrap(config.clone()),
        EngineHandle::bootstrap(config.clone()),
    );
    let a = a.expect("first viewport boots");
    let b = b.expect("second viewport boots");

    let modes = [a.mode(), b.mode()];
    assert_eq!(
        modes
            .iter()
            .filter(|mode| **mode == EngineMode::InProcess)
            .count(),
        1,
        "exactly one viewport embeds: {modes:?}"
    );
    assert_eq!(
        modes
            .iter()
            .filter(|mode| matches!(mode, EngineMode::Remote { .. }))
            .count(),
        1,
        "the other attaches over IPC: {modes:?}"
    );

    for handle in [&a, &b] {
        let mut deferred = handle.deferred_state().expect("lifecycle tracked");
        tokio::time::timeout(
            std::time::Duration::from_secs(5),
            wait_for_deferred_engine(&mut deferred),
        )
        .await
        .expect("readiness resolves")
        .expect("both viewports reach Ready");
    }

    b.shutdown().await;
    a.shutdown().await;
}

#[tokio::test]
async fn a_stranger_on_the_ipc_port_does_not_wedge_the_window() {
    // The port probe only proves *something* is listening. A process that
    // accepts TCP and never speaks WebSocket used to hang the dial forever;
    // now it times out and we embed instead, losing only the ability to
    // serve other viewports.
    let squatter = tokio::net::TcpListener::bind(("127.0.0.1", 0))
        .await
        .unwrap();
    let port = squatter.local_addr().unwrap().port();
    let dir = tempfile::tempdir().unwrap();
    let handle = EngineHandle::bootstrap(EngineBootConfig {
        data_dir: dir.path().to_path_buf(),
        ipc_port: port,
        edge_url: "http://127.0.0.1:1".into(),
        edge_token: None,
        org_id: None,
        workos_client_id: None,
        default_harness: HarnessId::Mock,
    })
    .await
    .expect("a taken port must not fail the boot");
    assert_eq!(handle.mode(), EngineMode::InProcess);
    assert!(
        handle
            .client()
            .call(methods::LIST_HARNESSES, serde_json::json!({}))
            .await
            .is_ok(),
        "the window still works over its own transport"
    );
    handle.shutdown().await;
    drop(squatter);
}

#[tokio::test]
async fn production_bootstrap_opens_local_data_without_sign_in() {
    let dir = tempfile::tempdir().unwrap();
    let handle = EngineHandle::bootstrap(EngineBootConfig {
        data_dir: dir.path().to_path_buf(),
        ipc_port: free_port().await,
        edge_url: "http://127.0.0.1:1".into(),
        edge_token: None,
        org_id: None,
        workos_client_id: Some("client_test".into()),
        default_harness: HarnessId::Mock,
    })
    .await
    .unwrap();

    assert_eq!(handle.engine_info().workspace_scope, WorkspaceScope::Local);
    let info: EngineInfo = handle
        .client()
        .call_as(methods::ENGINE_INFO, serde_json::json!({}))
        .await
        .unwrap();
    assert_eq!(info, *handle.engine_info());

    let mut auth = handle
        .client()
        .subscribe(methods::AUTH_STATUS, serde_json::json!({}))
        .await
        .unwrap();
    assert_eq!(
        parse_auth_state(&auth.recv().await.unwrap()),
        Some(AuthState::SignedOut)
    );
    let harnesses = handle
        .client()
        .call(methods::LIST_HARNESSES, serde_json::json!({}))
        .await
        .expect("local data RPC is immediately available");
    assert!(harnesses.as_array().is_some_and(|items| !items.is_empty()));
    assert!(
        !dir.path().join("orgs/dev-org/dev-user").exists(),
        "production boot must not create dev-user data"
    );
    assert!(dir.path().join("profiles/local").is_dir());
    handle.shutdown().await;
}

#[tokio::test]
async fn engine_info_is_available_while_cloud_onboarding_is_deferred() {
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(
        dir.path().join("session.json"),
        r#"{"refreshToken":"saved","user":{"id":"user_1","email":"u@example.com"}}"#,
    )
    .unwrap();
    let handle = EngineHandle::bootstrap(EngineBootConfig {
        data_dir: dir.path().to_path_buf(),
        ipc_port: free_port().await,
        edge_url: "http://127.0.0.1:1".into(),
        edge_token: None,
        org_id: None,
        workos_client_id: Some("client_test".into()),
        default_harness: HarnessId::Mock,
    })
    .await
    .unwrap();

    assert!(matches!(
        handle
            .deferred_state()
            .expect("embedded lifecycle")
            .borrow()
            .clone(),
        DeferredEngineState::Waiting
    ));

    let info: EngineInfo = handle
        .client()
        .call_as(methods::ENGINE_INFO, serde_json::json!({}))
        .await
        .expect("EngineInfo bypasses deferred cloud stores");
    assert_eq!(info.workspace_scope, WorkspaceScope::Synced);
    assert!(
        tokio::time::timeout(
            std::time::Duration::from_millis(100),
            handle
                .client()
                .call(methods::LIST_HARNESSES, serde_json::json!({})),
        )
        .await
        .is_err(),
        "cloud data waits for organization onboarding"
    );
    assert!(!dir.path().join("orgs").exists());
    handle.shutdown().await;
}

#[tokio::test]
async fn bootstrap_connects_when_daemon_is_listening() {
    // Stand in for `zeron headless`: an engine served over the WS IPC port.
    let daemon_dir = tempfile::tempdir().unwrap();
    let core = EngineCore::assemble(
        daemon_dir.path(),
        Arc::new(default_registry()),
        HarnessId::Mock,
        None,
    )
    .unwrap();
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    tokio::spawn(mast_rpc::serve_ws_listener(listener, core.rpc_service()));

    let ui_dir = tempfile::tempdir().unwrap();
    let handle = EngineHandle::bootstrap(EngineBootConfig {
        data_dir: ui_dir.path().to_path_buf(),
        ipc_port: port,
        edge_url: "http://127.0.0.1:1".into(),
        edge_token: None,
        org_id: None,
        workos_client_id: None,
        default_harness: HarnessId::Mock,
    })
    .await
    .unwrap();
    assert_eq!(
        handle.mode(),
        EngineMode::Remote {
            url: format!("ws://127.0.0.1:{port}")
        }
    );
    assert_eq!(
        handle.engine_info().workspace_scope,
        WorkspaceScope::Development
    );
    let harnesses = handle
        .client()
        .call(methods::LIST_HARNESSES, serde_json::json!({}))
        .await
        .unwrap();
    assert!(harnesses.as_array().is_some_and(|h| !h.is_empty()));
    assert!(matches!(
        handle
            .client()
            .call(methods::STOP_ENGINE, serde_json::json!({}))
            .await,
        Err(RpcError::UnknownMethod(method)) if method == methods::STOP_ENGINE
    ));
}

fn chat(id: &str, created_min: i64, last_msg_min: Option<i64>) -> Chat {
    let base = DateTime::parse_from_rfc3339("2026-07-19T12:00:00Z")
        .unwrap()
        .to_utc();
    Chat {
        id: id.into(),
        device_id: "dev".into(),
        title: None,
        archived: false,
        cwd: None,
        branch: None,
        checkout_id: None,
        source_context: None,
        config: None,
        last_message_preview: None,
        last_message_at: last_msg_min.map(|m| base + TimeDelta::minutes(m)),
        created_at: base + TimeDelta::minutes(created_min),
        harness_session_id: None,
        harness_session_cwd: None,
        actual_model: None,
        scheduled_task: None,
        scheduled_task_info: None,
        standing_role_successor: None,
        launch_role: None,
        hand_off_from: None,
        parent_chat_id: None,
        side_of: None,
        followup_of: None,
        side_absorbed_through: None,
        space_id: None,
        last_seen_at: None,
        room_gen: None,
        linked_pr_url: None,
        linked_pr_source: None,
        linked_ticket_id: None,
        linked_ticket_source: None,
    }
}

fn space(id: &str, device_id: &str, path: &str, created_min: i64) -> Space {
    let base = DateTime::parse_from_rfc3339("2026-07-19T12:00:00Z")
        .unwrap()
        .to_utc();
    Space {
        id: id.into(),
        device_id: device_id.into(),
        path: path.into(),
        name: None,
        git_detected: false,
        git_checked_at: None,
        checkout_id: None,
        created_at: base + TimeDelta::minutes(created_min),
    }
}

fn session(
    chat_id: &str,
    status: SessionStatus,
    updated_secs_ago: i64,
    now: DateTime<Utc>,
) -> Session {
    Session {
        last_completed_turn: None,
        awaiting_input: None,
        last_turn_tool_failures: None, todo_progress: None, job_wait: None,
        chat_id: chat_id.into(),
        device_id: "dev".into(),
        status,
        started_at: None,
        updated_at: now - TimeDelta::seconds(updated_secs_ago),
    }
}

fn user_entry(id: &str) -> SessionMessageEntry {
    SessionMessageEntry {
        id: id.into(),
        role: mast_doc::MessageRole::User,
        parts: Vec::new(),
        created_at: 0,
        device_id: "dev".into(),
        status: None,
        continuation_of: None,
    }
}

#[gpui::test]
fn opening_tail_is_visible_but_never_replaces_or_caches_complete_history(
    cx: &mut gpui::TestAppContext,
) {
    let state = cx.new(|_| AppState::new());
    state.update(cx, |state, cx| {
        let update = |id: &str| mast_doc::TranscriptUpdate {
            frame: TranscriptFrame::reset(&[user_entry(id)]),
            context_usage: None,
            replay_baseline: None,
        };
        state.select_chat(Some("whale".into()), cx);
        state
            .receive_opening_transcript_update(update("tail"), true, cx)
            .unwrap();
        assert_eq!(state.transcript[0].id, "tail");
        assert!(
            !state.transcript_replayed,
            "scroll-anchor fallback must await full history"
        );
        state.select_chat(None, cx);
        assert!(
            state.transcript_cache.is_empty(),
            "a preview is not a complete cached copy"
        );
        state.select_chat(Some("whale".into()), cx);
        state
            .receive_opening_transcript_update(update("full"), false, cx)
            .unwrap();
        state
            .receive_opening_transcript_update(update("tail"), true, cx)
            .unwrap();
        assert_eq!(
            state.transcript[0].id, "full",
            "reconnect must preserve the full view"
        );
        state.select_chat(None, cx);
        state.select_chat(Some("whale".into()), cx);
        state
            .receive_opening_transcript_update(update("tail"), true, cx)
            .unwrap();
        assert_eq!(
            state.transcript[0].id, "full",
            "revisit must preserve the cache"
        );
    });
}

#[gpui::test]
fn restored_chat_full_hydration_repaints_without_a_user_mutation(cx: &mut gpui::TestAppContext) {
    let state = cx.new(|_| AppState::new());
    let transcript = cx.new(|cx| crate::transcript::Transcript::new(state.clone(), cx));
    state.update(cx, |state, cx| {
        state.select_chat(Some("restored".into()), cx);
    });

    let preview = mast_doc::TranscriptUpdate {
        frame: TranscriptFrame::reset(&[]),
        context_usage: None,
        replay_baseline: Some(mast_doc::TranscriptBaseline::default()),
    };
    let preview_prepared = crate::transcript::TranscriptPreparation::default()
        .prepare(&preview)
        .unwrap();
    state.update(cx, |state, cx| {
        state
            .receive_prepared_opening_transcript_update(
                "restored",
                preview,
                preview_prepared,
                true,
                cx,
            )
            .unwrap();
    });
    cx.run_until_parked();
    cx.update(|cx| {
        assert!(transcript.read(cx).rows().is_empty());
        assert!(!state.read(cx).transcript_replayed);
    });

    let entries = vec![user_entry("history")];
    let full = mast_doc::TranscriptUpdate {
        frame: TranscriptFrame::reset(&entries),
        context_usage: None,
        replay_baseline: Some(mast_doc::TranscriptBaseline::capture(&entries)),
    };
    let full_prepared = crate::transcript::TranscriptPreparation::default()
        .prepare(&full)
        .unwrap();
    state.update(cx, |state, cx| {
        state
            .receive_prepared_opening_transcript_update("restored", full, full_prepared, false, cx)
            .unwrap();
    });
    cx.run_until_parked();

    cx.update(|cx| {
        assert!(state.read(cx).transcript_replayed);
        assert_eq!(state.read(cx).transcript[0].id, "history");
        assert_eq!(transcript.read(cx).rows().len(), 1);
    });
}

#[gpui::test]
fn whale_transcript_revisit_is_synchronous_and_fresh_reset_wins(cx: &mut gpui::TestAppContext) {
    let state = cx.new(|_| AppState::new());
    state.update(cx, |state, cx| {
        state.select_chat(Some("whale".into()), cx);
        let entries: Vec<_> = (0..2000)
            .map(|i| {
                let mut entry = user_entry(&format!("message-{i}"));
                entry.parts.push(mast_doc::MessagePart::Text {
                    id: "text".into(),
                    text: "x".repeat(2048),
                });
                entry
            })
            .collect();
        state.apply_transcript(entries);
        let allocation = state.transcript.as_ptr();
        for _ in 0..10 {
            state.select_chat(Some("other".into()), cx);
            assert!(
                state.transcript.is_empty(),
                "never show another chat's rows"
            );
            state.select_chat(Some("whale".into()), cx);
            assert_eq!(
                state.transcript.len(),
                2000,
                "revisit must render before any RPC frame"
            );
            assert_eq!(
                state.transcript.as_ptr(),
                allocation,
                "move whale payloads, don't copy them"
            );
            assert!(state.transcript_replayed);
            assert!(
                state
                    .transcript_baseline("whale")
                    .unwrap()
                    .covers(&state.transcript[0])
            );
        }
        state
            .apply_transcript_frame(TranscriptFrame::reset(&[user_entry(
                "new-authoritative-row",
            )]))
            .unwrap();
        assert_eq!(state.transcript.len(), 1);
        assert_eq!(state.transcript[0].id, "new-authoritative-row");
        state.select_chat(None, cx);
        state.select_chat(Some("whale".into()), cx);
        assert_eq!(state.transcript[0].id, "new-authoritative-row");
        // An authoritative empty reset must still be honored.
        state
            .apply_transcript_frame(TranscriptFrame::reset(&[]))
            .unwrap();
        assert!(state.transcript.is_empty());
    });
}

#[gpui::test]
fn cached_transcript_skips_opening_tail_and_accepts_authoritative_reset(
    cx: &mut gpui::TestAppContext,
) {
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    let _guard = runtime.enter();
    let (out, mut requests) = tokio::sync::mpsc::channel::<String>(16);
    let (replies, inbound) = tokio::sync::mpsc::channel::<String>(16);
    let state = cx.new(|_| AppState::new());
    state.update(cx, |state, cx| {
        state.select_chat(Some("cached".into()), cx);
        state.apply_transcript(vec![user_entry("cached-entry")]);
        state.select_chat(None, cx);
        state.set_test_engine(EngineHandle::from_test_client(RpcClient::new(out, inbound)));
        state.select_chat(Some("cached".into()), cx);
        assert_eq!(state.transcript[0].id, "cached-entry");
    });
    cx.run_until_parked();
    runtime.block_on(tokio::task::yield_now());
    let request_id = loop {
        let request: serde_json::Value =
            serde_json::from_str(&requests.try_recv().expect("watch request")).unwrap();
        if request["method"] == methods::WATCH_DOC_MESSAGES {
            break request["id"].clone();
        }
    };
    // A malformed provisional body proves the cached watch does not
    // decode the unused tail or restart before the authoritative reset.
    replies
        .try_send(
            serde_json::json!({"id": request_id, "item": {"historyPending": true, "reset": "invalid"}}).to_string(),
        )
        .unwrap();
    let entries = vec![user_entry("updated-entry")];
    let update = mast_doc::TranscriptUpdate {
        frame: TranscriptFrame::reset(&entries),
        context_usage: None,
        replay_baseline: Some(mast_doc::TranscriptBaseline::capture(&entries)),
    };
    replies
        .try_send(serde_json::json!({"id": request_id, "item": update}).to_string())
        .unwrap();
    let start = std::time::Instant::now();
    loop {
        runtime.block_on(tokio::task::yield_now());
        cx.run_until_parked();
        if state.read_with(cx, |state, _| {
            state
                .transcript
                .first()
                .is_some_and(|entry| entry.id == "updated-entry")
        }) {
            break;
        }
        assert!(
            start.elapsed() < std::time::Duration::from_secs(5),
            "authoritative reset did not arrive"
        );
        std::thread::yield_now();
    }
    state.update(cx, |state, cx| {
        state.select_chat(None, cx);
        state.select_chat(Some("cached".into()), cx);
        assert_eq!(
            state.transcript[0].id, "updated-entry",
            "cache must retain the fresh reset"
        );
        state.select_chat(None, cx);
    });
}

#[gpui::test]
fn transcript_revisit_cache_is_bounded_and_account_scoped(cx: &mut gpui::TestAppContext) {
    let state = cx.new(|_| AppState::new());
    state.update(cx, |state, cx| {
        for i in 0..20 {
            state.select_chat(Some(format!("chat-{i}")), cx);
            state.apply_transcript(vec![user_entry("row")]);
        }
        state.select_chat(None, cx);
        assert_eq!(state.transcript_cache.len(), TRANSCRIPT_CACHE_CAP);
        state.select_chat(Some("chat-0".into()), cx);
        assert!(state.transcript.is_empty(), "oldest entry was evicted");
        state.apply_chats(vec![chat("chat-19", 0, None)]);
        assert_eq!(
            state.transcript_cache.len(),
            1,
            "deleted chats leave no cached rows"
        );
        state.prepare_runtime_replacement(cx);
        state.select_chat(Some("chat-19".into()), cx);
        assert!(
            state.transcript.is_empty(),
            "account replacement must clear cached content"
        );
        assert!(state.transcript_cache.is_empty());
    });
}

#[gpui::test]
fn transcript_cache_rejects_oversize_and_unloaded_entries(cx: &mut gpui::TestAppContext) {
    let state = cx.new(|_| AppState::new());
    state.update(cx, |state, cx| {
        state.select_chat(Some("loading".into()), cx);
        state.select_chat(Some("oversize".into()), cx);
        assert!(state.transcript_cache.is_empty());
        let mut entry = user_entry("large");
        entry.parts.push(mast_doc::MessagePart::Text {
            id: "text".into(),
            text: "x".repeat(TRANSCRIPT_CACHE_BYTES + 1),
        });
        state.apply_transcript(vec![entry]);
        state.select_chat(None, cx);
        assert!(
            state.transcript_cache.is_empty(),
            "byte budget applies even to one whale"
        );
    });
}

#[test]
fn shell_fingerprint_ignores_streaming_fields_and_tracks_what_the_shell_shows() {
    let now = Utc::now();
    let mut state = AppState::new();
    state.chats = vec![chat("a", 0, Some(10)), chat("b", 0, Some(5))];
    state.selected_chat = Some("a".into());
    let base = state.shell_fingerprint(now);

    // Streaming into the selected chat touches none of what the shell reads.
    state.transcript_revision += 1;
    state.transcript.clear();
    state.queue.clear();
    state.context_usage = Some(mast_proto::ContextUsage {
        tokens: Some(10),
        ..Default::default()
    });
    assert_eq!(state.shell_fingerprint(now), base);

    // What the shell does render moves it.
    let mut changed = vec![];
    let mut probe = |name: &'static str, state: &mut AppState, edit: &dyn Fn(&mut AppState)| {
        edit(state);
        changed.push((name, state.shell_fingerprint(now) != base));
        state.chats = vec![chat("a", 0, Some(10)), chat("b", 0, Some(5))];
        state.selected_chat = Some("a".into());
        state.connection = ConnectionStatus::Connecting;
        state.auth = None;
        state.local_device_id = None;
        state.selected_space = None;
        state.connectivity = Default::default();
        state.pending_sends.clear();
    };
    probe("title", &mut state, &|s| {
        s.chats[1].title = Some("New".into())
    });
    probe("selection", &mut state, &|s| {
        s.selected_chat = Some("b".into())
    });
    probe("connection", &mut state, &|s| {
        s.connection = ConnectionStatus::Ready
    });
    probe("auth", &mut state, &|s| {
        s.auth = Some(mast_proto::AuthState::SignedOut)
    });
    probe("local device", &mut state, &|s| {
        s.local_device_id = Some("d".into())
    });
    probe("selected space", &mut state, &|s| {
        s.selected_space = Some("sp".into())
    });
    probe("pending send", &mut state, &|s| {
        s.begin_pending_send("a", "m1", now)
    });
    for (name, moved) in changed {
        assert!(moved, "{name} must change the shell fingerprint");
    }
}

#[test]
fn shell_fingerprint_follows_running_subagents() {
    let now = Utc::now();
    let mut state = AppState::new();
    state.chats = vec![chat("a", 0, Some(10))];
    state.selected_chat = Some("a".into());
    let turn = |status: &str| -> SessionMessageEntry {
        serde_json::from_value(serde_json::json!({
            "id": "turn", "role": "assistant", "createdAt": 0, "deviceId": "d",
            "parts": [{"id": "s1", "kind": "tool", "resolved": true,
                "call": {"kind": "unknown", "name": "Agent: audit"},
                "subagentRef": "a--sub--s1", "subagentStatus": status}],
        }))
        .unwrap()
    };
    state.apply_transcript(vec![turn("running")]);
    let running = state.shell_fingerprint(now);
    assert_eq!(state.running_activity("a").len(), 1);
    assert!(
        state.running_activity("b").is_empty(),
        "only the selected chat"
    );
    state.apply_transcript(vec![turn("done")]);
    assert_ne!(
        state.shell_fingerprint(now),
        running,
        "the header drops the activity"
    );
}

#[test]
fn shell_fingerprint_follows_a_send_overlay_expiring_with_time_alone() {
    let now = Utc::now();
    let mut state = AppState::new();
    state.chats = vec![chat("a", 0, Some(10))];
    state.begin_pending_send("a", "m1", now);
    let early = state.shell_fingerprint(now);
    let late = state.shell_fingerprint(now + TimeDelta::milliseconds(UNDELIVERED_GRACE_MS + 1));
    assert_ne!(early, late, "the Failed overlay needs a repaint");
}

#[test]
fn transcript_revision_tracks_replay_echoes_and_subagent_content() {
    let mut state = AppState::new();
    state.selected_chat = Some("c".into());
    let initial = state.transcript_revision;
    state.apply_transfers(Vec::new());
    state.apply_auth(AuthState::SignedOut);
    assert_eq!(
        state.transcript_revision, initial,
        "unrelated notifications are inert"
    );

    state.push_echo("c", user_entry("m1"));
    let echo = state.transcript_revision;
    assert_ne!(echo, initial);
    state.push_echo("c", user_entry("m1"));
    state.remove_echo("c", "absent");
    assert_eq!(
        state.transcript_revision, echo,
        "unchanged echoes do not invalidate"
    );
    state.apply_transcript(vec![user_entry("m1")]);
    assert!(state.pending_echoes().is_empty());
    assert_ne!(
        state.transcript_revision, echo,
        "echo-to-replay handoff invalidates"
    );

    let before_reset = state.transcript_revision;
    state
        .apply_transcript_frame(TranscriptFrame::Reset { reset: Vec::new() })
        .unwrap();
    assert!(state.transcript_replayed);
    assert_ne!(
        state.transcript_revision, before_reset,
        "empty replay is authoritative"
    );

    let before_subagent = state.transcript_revision;
    state.set_subagent_snapshot("sub".into(), vec![user_entry("nested")]);
    assert_ne!(state.transcript_revision, before_subagent);
    let before_close = state.transcript_revision;
    state.unwatch_subagent_doc("sub");
    assert!(state.sub_transcript("sub").is_empty());
    assert_ne!(state.transcript_revision, before_close);
}

fn device(id: &str, name: &str) -> Device {
    Device {
        id: id.into(),
        name: name.into(),
        platform: "macos".into(),
        last_seen_at: None,
        created_at: None,
        version: None,
        cursor_sdk_version: None,
        capabilities: Vec::new(),
    }
}

#[test]
fn session_heartbeats_preserve_freshness_without_redrawing_unchanged_status() {
    let mut state = AppState::new();
    let now = Utc::now();
    let mut row = Session {
        last_completed_turn: None,
        awaiting_input: None,
        last_turn_tool_failures: None, todo_progress: None, job_wait: None,
        chat_id: "chat".into(),
        device_id: "host".into(),
        status: SessionStatus::Working,
        started_at: Some(now),
        updated_at: now,
    };
    assert!(state.apply_sessions_at(vec![row.clone()], now));
    row.updated_at = now + TimeDelta::seconds(30);
    assert!(!state.apply_sessions_at(vec![row.clone()], now + TimeDelta::seconds(30)));
    assert_eq!(state.sessions[0].updated_at, row.updated_at);
    assert_eq!(
        state.indicator_for("chat", now + TimeDelta::seconds(60)),
        Indicator::Working
    );
    assert!(state.apply_sessions_at(vec![row.clone()], now + TimeDelta::seconds(76)));
    row.updated_at = now + TimeDelta::seconds(80);
    assert!(state.apply_sessions_at(vec![row.clone()], now + TimeDelta::seconds(80)));
    row.status = SessionStatus::AwaitingInput;
    assert!(state.apply_sessions_at(vec![row.clone()], now + TimeDelta::seconds(80)));
    row.status = SessionStatus::Idle;
    row.started_at = None;
    assert!(state.apply_sessions_at(vec![row], now + TimeDelta::seconds(80)));
    assert!(state.apply_sessions_at(vec![], now + TimeDelta::seconds(80)));
}

#[test]
fn unchanged_device_heartbeat_still_retires_stale_session_indicators() {
    let mut state = AppState::new();
    let now = Utc::now();
    state.sessions = vec![Session {
        last_completed_turn: None,
        awaiting_input: None,
        last_turn_tool_failures: None, todo_progress: None, job_wait: None,
        chat_id: "chat".into(),
        device_id: "host".into(),
        status: SessionStatus::Working,
        started_at: Some(now),
        updated_at: now,
    }];
    let mut row = device("host", "Host");
    row.last_seen_at = Some(now);
    assert!(state.apply_devices_at(vec![row.clone()], now));
    row.last_seen_at = Some(now + TimeDelta::seconds(30));
    assert!(!state.apply_devices_at(vec![row.clone()], now + TimeDelta::seconds(30)));
    row.last_seen_at = Some(now + TimeDelta::seconds(46));
    assert!(state.apply_devices_at(vec![row], now + TimeDelta::seconds(46)));
    assert_eq!(
        state.indicator_for("chat", now + TimeDelta::seconds(46)),
        Indicator::None
    );
    let mut recovered = state.sessions.clone();
    recovered[0].updated_at = now + TimeDelta::seconds(47);
    assert!(
        state.apply_sessions_at(recovered, now + TimeDelta::seconds(47)),
        "a heartbeat must immediately restore an indicator retired by a device tick"
    );
}

#[test]
fn device_heartbeats_keep_freshness_without_repainting_unchanged_presentation() {
    let mut state = AppState::new();
    let now = Utc::now();
    let mut row = device("host", "Host");
    row.last_seen_at = Some(now);
    assert!(state.apply_devices_at(vec![row.clone()], now));
    row.last_seen_at = Some(now + TimeDelta::seconds(15));
    assert!(!state.apply_devices_at(vec![row.clone()], now + TimeDelta::seconds(15)));
    assert_eq!(state.devices[0].last_seen_at, row.last_seen_at);
    // The settings label still advances even before the presence dot expires.
    assert!(state.apply_devices_at(vec![row.clone()], now + TimeDelta::seconds(75)));
    // An identical frame must redraw when presence crosses the expiry boundary.
    assert!(state.apply_devices_at(vec![row.clone()], now + TimeDelta::seconds(86)));
    assert!(!state.device_online("host", now + TimeDelta::seconds(86)));
    row.last_seen_at = Some(now + TimeDelta::seconds(90));
    assert!(state.apply_devices_at(vec![row.clone()], now + TimeDelta::seconds(90)));
    assert!(state.device_online("host", now + TimeDelta::seconds(90)));
    row.name = "Renamed".into();
    assert!(state.apply_devices_at(vec![row.clone()], now + TimeDelta::seconds(90)));
    row.version = Some("9.0.0".into());
    assert!(state.apply_devices_at(vec![row], now + TimeDelta::seconds(90)));
    assert!(state.apply_devices_at(vec![], now + TimeDelta::seconds(90)));
    assert!(!state.apply_devices_at(vec![], now + TimeDelta::seconds(90)));
}

#[test]
fn local_workspace_hides_the_unknown_device_sentinel() {
    let mut state = AppState::new();
    state.workspace_scope = Some(WorkspaceScope::Local);
    state.local_device_id = Some("local".into());

    state.apply_devices(vec![
        device("local", "unknown-device"),
        device("remote", "unknown-device"),
    ]);

    assert_eq!(state.device_name("local"), Some("Local"));
    assert_eq!(state.device_name("remote"), Some("unknown-device"));

    state.apply_devices(vec![device("local", "José's MacBook Pro")]);
    assert_eq!(state.device_name("local"), Some("José's MacBook Pro"));
}

#[test]
fn device_version_change_reenables_change_request_capability() {
    let mut state = AppState::new();
    state
        .change_requests
        .mark_unsupported("remote".into(), Some("0.2.2".into()));
    let mut old = device("remote", "Remote");
    old.version = Some("0.2.2".into());
    state.apply_devices(vec![old]);
    assert!(!state.change_requests.is_supported("remote"));

    let mut upgraded = device("remote", "Remote");
    upgraded.version = Some("0.2.3".into());
    state.apply_devices(vec![upgraded]);
    assert!(state.change_requests.is_supported("remote"));
}

#[test]
fn transfer_percent_tracks_snapshots_by_upload_id() {
    let mut s = AppState::new();
    assert_eq!(s.transfer_percent("u1"), None);

    let frame = |id: &str, done, total| mast_proto::TransferProgress {
        upload_id: id.into(),
        file_name: "a.png".into(),
        done,
        total,
    };
    s.apply_transfers(vec![frame("u1", 430, 1_000), frame("u2", 0, 400)]);
    assert_eq!(s.transfer_percent("u1"), Some(43));
    assert_eq!(s.transfer_percent("u2"), Some(0));
    assert_eq!(s.transfer_percent("other"), None);

    // The last point belongs to the commit — never a stuck 100%; b64
    // padding overshoot stays clamped too.
    s.apply_transfers(vec![frame("u1", 1_000, 1_000), frame("u3", 12, 0)]);
    assert_eq!(s.transfer_percent("u1"), Some(99));
    // Zero-total renders indeterminate, not a division blowup.
    assert_eq!(s.transfer_percent("u3"), None);
    // Snapshots REPLACE: u2's transfer retired with its entry.
    assert_eq!(s.transfer_percent("u2"), None);

    s.apply_transfers(Vec::new());
    assert_eq!(s.transfer_percent("u1"), None);
}

#[test]
fn upload_progress_percent_clamps_and_clears() {
    use std::sync::Arc;
    use std::sync::atomic::{AtomicU64, Ordering};
    let mut s = AppState::new();
    assert_eq!(s.upload_progress_percent(), None);

    let done = Arc::new(AtomicU64::new(0));
    s.begin_upload_progress(1_000, done.clone());
    assert_eq!(s.upload_progress_percent(), Some(0));
    done.store(430, Ordering::Relaxed);
    assert_eq!(s.upload_progress_percent(), Some(43));
    // The last point belongs to commit+queue — never show a stuck 100%.
    done.store(1_000, Ordering::Relaxed);
    assert_eq!(s.upload_progress_percent(), Some(99));
    // Overshoot (b64 padding rounding) stays clamped.
    done.store(1_002, Ordering::Relaxed);
    assert_eq!(s.upload_progress_percent(), Some(99));

    s.end_upload_progress();
    assert_eq!(s.upload_progress_percent(), None);

    // A zero-byte total renders as plain "Sending…", not a percent.
    s.begin_upload_progress(0, Arc::new(AtomicU64::new(0)));
    assert_eq!(s.upload_progress_percent(), None);
}

#[test]
fn send_pending_overlays_working_until_the_grace_window() {
    let now = Utc::now();
    let s_chat = chat("c", 0, Some(10)); // unseen, no session row
    let mut s = AppState::new();
    assert_eq!(s.display_status_for(&s_chat, now), ChatIndicator::Completed);
    assert_eq!(s.indicator_for("c", now), Indicator::None);
    s.begin_pending_send("c", "m1", now);
    assert_eq!(s.display_status_for(&s_chat, now), ChatIndicator::Working);
    assert_eq!(s.indicator_for("c", now), Indicator::Working);
    // Time-bounded: an offline host must not leave an eternal spinner —
    // past the grace the overlay yields (and `send_undelivered` takes
    // over with the explicit failed state).
    let later = now + TimeDelta::milliseconds(UNDELIVERED_GRACE_MS + 1);
    assert_eq!(
        s.display_status_for(&s_chat, later),
        ChatIndicator::Completed
    );
    assert_eq!(s.indicator_for("c", later), Indicator::None);
    assert!(s.send_undelivered("c", later));
}

#[test]
fn send_pending_acked_when_the_host_writes_the_message_back() {
    let now = Utc::now();
    let mut s = AppState::new();
    s.selected_chat = Some("c".into());
    s.begin_pending_send("c", "m1", now);
    // A frame without the message keeps the overlay.
    s.apply_transcript(vec![user_entry("other")]);
    assert!(s.send_pending("c", now));
    // The host executed the command: our id comes back in the doc.
    s.apply_transcript(vec![user_entry("other"), user_entry("m1")]);
    assert!(!s.send_pending("c", now));
}

#[test]
fn send_failure_cleanup_only_ends_its_own_overlay() {
    let now = Utc::now();
    let mut s = AppState::new();
    s.begin_pending_send("c", "m1", now);
    s.begin_pending_send("c", "m2", now); // quick resend superseded m1
    s.end_pending_send("c", "m1"); // m1's failure cleanup arrives late
    assert!(s.send_pending("c", now), "m2's overlay must survive");
    s.end_pending_send("c", "m2");
    assert!(!s.send_pending("c", now));
}

#[test]
fn chats_sort_by_last_message_desc_with_created_fallback() {
    let mut chats = vec![
        chat("a", 0, Some(10)),
        chat("b", 5, None), // no messages → keys on created_at (+5min)
        chat("c", 1, Some(30)),
        chat("d", 40, None), // created after every message
    ];
    sort_chats(&mut chats);
    let order: Vec<&str> = chats.iter().map(|c| c.id.as_str()).collect();
    assert_eq!(order, ["d", "c", "a", "b"]);
}

#[test]
fn chat_sort_ties_are_deterministic() {
    let mut chats = vec![chat("z", 0, Some(10)), chat("a", 0, Some(10))];
    sort_chats(&mut chats);
    assert_eq!(chats[0].id, "a");
}

#[test]
fn working_indicator_staleness() {
    let now = Utc::now();
    // Fresh working session shows.
    let fresh = session("c", SessionStatus::Working, 10, now);
    assert_eq!(effective_indicator(Some(&fresh), now), Indicator::Working);
    // Stale working session is suppressed — crashed backend, not eternal spinner.
    let stale = session("c", SessionStatus::Working, 46, now);
    assert_eq!(effective_indicator(Some(&stale), now), Indicator::None);
    // Exactly at the boundary still shows (strictly-older-than semantics).
    let edge = session("c", SessionStatus::Working, 45, now);
    assert_eq!(effective_indicator(Some(&edge), now), Indicator::Working);
    // Future timestamps (clock skew) count as fresh.
    let skewed = session("c", SessionStatus::Working, -30, now);
    assert_eq!(effective_indicator(Some(&skewed), now), Indicator::Working);
}

#[test]
fn indicator_kinds() {
    let now = Utc::now();
    assert_eq!(effective_indicator(None, now), Indicator::None);
    let idle = session("c", SessionStatus::Idle, 0, now);
    assert_eq!(effective_indicator(Some(&idle), now), Indicator::None);
    // Errored is not staleness-gated: the error stays visible.
    let errored = session("c", SessionStatus::Errored, 600, now);
    assert_eq!(effective_indicator(Some(&errored), now), Indicator::Errored);
    let awaiting = session("c", SessionStatus::AwaitingInput, 5, now);
    assert_eq!(
        effective_indicator(Some(&awaiting), now),
        Indicator::AwaitingInput
    );
    let awaiting_stale = session("c", SessionStatus::AwaitingInput, 300, now);
    assert_eq!(
        effective_indicator(Some(&awaiting_stale), now),
        Indicator::None
    );
}

#[test]
fn display_status_derivation() {
    let now = Utc::now();
    let mut c = chat("c", 0, Some(10));
    // Live states win regardless of seen.
    let working = session("c", SessionStatus::Working, 5, now);
    assert_eq!(
        display_status(&c, Some(&working), now),
        ChatIndicator::Working
    );
    let awaiting = session("c", SessionStatus::AwaitingInput, 5, now);
    assert_eq!(
        display_status(&c, Some(&awaiting), now),
        ChatIndicator::AwaitingInput
    );
    // Finished + unseen = Completed (no session row at all).
    assert_eq!(display_status(&c, None, now), ChatIndicator::Completed);
    // Idle session + unseen = Completed.
    let idle = session("c", SessionStatus::Idle, 5, now);
    assert_eq!(
        display_status(&c, Some(&idle), now),
        ChatIndicator::Completed
    );
    // Stale working session falls back to the seen check.
    let stale = session("c", SessionStatus::Working, 300, now);
    assert_eq!(
        display_status(&c, Some(&stale), now),
        ChatIndicator::Completed
    );
    // Seen after the last message = Idle.
    c.last_seen_at = c.last_message_at.map(|t| t + TimeDelta::minutes(1));
    assert_eq!(display_status(&c, Some(&idle), now), ChatIndicator::Idle);
    // Errored + unseen = Errored; seen clears it to Idle.
    let errored = session("c", SessionStatus::Errored, 600, now);
    assert_eq!(display_status(&c, Some(&errored), now), ChatIndicator::Idle);
    c.last_seen_at = None;
    assert_eq!(
        display_status(&c, Some(&errored), now),
        ChatIndicator::Errored
    );
    // No messages at all: nothing to see — Idle.
    let fresh = chat("f", 0, None);
    assert_eq!(display_status(&fresh, None, now), ChatIndicator::Idle);
}

#[test]
fn active_list_sorts_by_recency_only_status_never_moves_rows() {
    let a = chat("a", 0, Some(10)); // Completed (older)
    let b = chat("b", 0, Some(20)); // Completed (newer)
    let c = chat("c", 0, Some(5)); // AwaitingInput
    let d = chat("d", 0, Some(1)); // Working
    let mut rows = vec![
        (ChatIndicator::Completed, &a),
        (ChatIndicator::Completed, &b),
        (ChatIndicator::AwaitingInput, &c),
        (ChatIndicator::Working, &d),
    ];
    sort_active(&mut rows);
    let order: Vec<&str> = rows.iter().map(|(_, c)| c.id.as_str()).collect();
    assert_eq!(order, ["b", "a", "c", "d"], "recency desc, status ignored");

    // Opening a completed session (completed → seen → idle) must NOT
    // change its position (user report: rows jumped under the pointer).
    let mut seen = vec![
        (ChatIndicator::Idle, &a),
        (ChatIndicator::Completed, &b),
        (ChatIndicator::AwaitingInput, &c),
        (ChatIndicator::Working, &d),
    ];
    sort_active(&mut seen);
    let order_after: Vec<&str> = seen.iter().map(|(_, c)| c.id.as_str()).collect();
    assert_eq!(order, order_after);
}

#[test]
fn tabs_order_by_creation_not_activity() {
    let a = chat("a", 5, Some(100)); // created later, very active
    let b = chat("b", 1, Some(2));
    let mut tabs = vec![&a, &b];
    sort_tabs(&mut tabs);
    let order: Vec<&str> = tabs.iter().map(|c| c.id.as_str()).collect();
    assert_eq!(order, ["b", "a"]);
}

#[test]
fn apply_spaces_sorts_and_heals_selection() {
    let mut state = AppState::new();
    state.apply_spaces(vec![
        space("s2", "dev", "/b", 2),
        space("s1", "dev", "/a", 1),
    ]);
    let ids: Vec<&str> = state.spaces.iter().map(|s| s.id.as_str()).collect();
    assert_eq!(ids, ["s1", "s2"]);
    // First frame auto-selects the first space.
    assert_eq!(state.selected_space.as_deref(), Some("s1"));
    state.selected_space = Some("s2".into());
    // Vanished selection heals to the first space.
    state.apply_spaces(vec![space("s1", "dev", "/a", 1)]);
    assert_eq!(state.selected_space.as_deref(), Some("s1"));
    // No spaces at all: selection clears.
    state.apply_spaces(vec![]);
    assert_eq!(state.selected_space, None);
}

fn outline_snapshot(space_id: &str, revision: u64, title: &str) -> mast_proto::WorkOutlineSnapshot {
    let mut snapshot = crate::work_outline::store::fixture_snapshot(space_id);
    snapshot.revision = revision;
    snapshot.items[0].title = title.into();
    snapshot
}

fn outline_titles(state: &AppState, space_id: &str) -> Option<String> {
    state
        .work_outline(space_id)
        .snapshot()
        .map(|snapshot| snapshot.items[0].title.clone())
}

#[test]
fn work_outline_visible_set_is_sorted_deduped_and_change_detected() {
    let mut state = AppState::new();
    assert!(state.record_work_outline_visible(vec!["b".into(), "a".into(), "b".into()]));
    assert_eq!(state.work_outline_visible, ["a", "b"]);
    assert!(!state.record_work_outline_visible(vec!["a".into(), "b".into()]));
    assert!(state.record_work_outline_visible(vec![]));
}

#[test]
fn work_outline_frames_apply_only_for_visible_spaces_and_only_on_change() {
    let mut state = AppState::new();
    // Nobody declared the Space visible: a straggler frame is dropped.
    assert!(!state.apply_work_outline_frame("s1", outline_snapshot("s1", 1, "A")));
    assert!(outline_titles(&state, "s1").is_none());

    state.record_work_outline_visible(vec!["s1".into()]);
    assert!(state.apply_work_outline_frame("s1", outline_snapshot("s1", 1, "A")));
    assert_eq!(outline_titles(&state, "s1").as_deref(), Some("A"));
    // Same content with a newer revision is not a change (no notify).
    assert!(!state.apply_work_outline_frame("s1", outline_snapshot("s1", 2, "A")));
    assert!(state.apply_work_outline_frame("s1", outline_snapshot("s1", 3, "B")));
    assert_eq!(outline_titles(&state, "s1").as_deref(), Some("B"));
    // A frame naming a different Space never lands under this key.
    assert!(!state.apply_work_outline_frame("s1", outline_snapshot("s2", 4, "C")));
    assert_eq!(outline_titles(&state, "s1").as_deref(), Some("B"));
}

#[test]
fn work_outline_failures_keep_the_last_good_snapshot_but_unsupported_wins() {
    let mut state = AppState::new();
    state.record_work_outline_visible(vec!["s1".into()]);
    assert!(matches!(
        state.work_outline("s1"),
        crate::work_outline::WorkOutlineLoad::Loading
    ));
    assert!(state.apply_work_outline_failure("s1", "transport: reset"));
    assert!(matches!(
        state.work_outline("s1"),
        crate::work_outline::WorkOutlineLoad::Failed(_)
    ));
    state.apply_work_outline_frame("s1", outline_snapshot("s1", 1, "A"));
    // A transient failure after a good frame keeps the snapshot.
    assert!(!state.apply_work_outline_failure("s1", "transport: reset"));
    assert_eq!(outline_titles(&state, "s1").as_deref(), Some("A"));
    // An unsupported host replaces it.
    assert!(state.apply_work_outline_failure("s1", "unknown method: WatchWorkOutline"));
    assert!(matches!(
        state.work_outline("s1"),
        crate::work_outline::WorkOutlineLoad::Unsupported
    ));
    // Not visible: ignored.
    assert!(!state.apply_work_outline_failure("other", "unknown method: x"));
}

#[test]
fn sidebar_outline_sections_watch_live_spaces_without_overview() {
    let mut state = AppState::new();
    state.spaces = vec![space("s1", "dev", "/a", 1), space("s2", "dev", "/b", 2)];
    assert!(state.desired_work_outline_spaces().is_empty());
    state.sidebar_outline_sections = true;
    assert_eq!(state.desired_work_outline_spaces().len(), 2);
    assert!(state.apply_work_outline_frame("s2", outline_snapshot("s2", 1, "Sidebar group")));
    assert!(!state.apply_work_outline_frame("missing", outline_snapshot("missing", 1, "Missing")));
    state.sidebar_outline_sections = false;
    assert!(state.desired_work_outline_spaces().is_empty());
    assert!(!state.apply_work_outline_frame("s2", outline_snapshot("s2", 2, "Late frame")));
}

#[test]
fn change_request_retry_backs_off_only_for_rejected_requests() {
    let rejected = RpcError::BadParams("cwd is not a known checkout".into());
    let delays: Vec<u64> = (0..10)
        .map(|attempt| change_request_retry_delay(&rejected, attempt).as_secs())
        .collect();
    assert_eq!(delays, [2, 4, 8, 16, 32, 64, 128, 256, 300, 300]);
    let transport = RpcError::Transport("socket closed".into());
    let delays: Vec<u64> = (0..7)
        .map(|attempt| change_request_retry_delay(&transport, attempt).as_secs())
        .collect();
    assert_eq!(delays, [2, 4, 8, 16, 30, 30, 30]);
}

/// Post-mortem 2026-11-16 (P1): a rejected watch (deleted worktree) must
/// not retry faster than its backoff. Over simulated minutes its attempts
/// stay few; a transport failure stays bounded too.
#[test]
fn change_request_retries_stay_within_a_budget_over_simulated_minutes() {
    let attempts_within = |err: &RpcError, minutes: u64| {
        let limit = std::time::Duration::from_secs(minutes * 60);
        let mut elapsed = std::time::Duration::ZERO;
        let mut attempts = 0u32;
        while elapsed <= limit {
            attempts += 1;
            elapsed += change_request_retry_delay(err, attempts - 1);
        }
        attempts
    };
    let rejected = RpcError::BadParams("cwd is not a known checkout".into());
    // 2 s fixed would be 150 attempts in 5 minutes; the ladder makes it 8.
    assert_eq!(attempts_within(&rejected, 5), 8);
    // 10 minutes: one more at the 300 s ceiling, never a fixed-rate loop.
    assert_eq!(attempts_within(&rejected, 10), 9);
    // Every delay is non-decreasing (never speeds back up).
    let delays: Vec<_> = (0..20)
        .map(|attempt| change_request_retry_delay(&rejected, attempt))
        .collect();
    assert!(delays.windows(2).all(|pair| pair[0] <= pair[1]));
    let transport = RpcError::Transport("socket closed".into());
    assert!(
        attempts_within(&transport, 5) <= 14,
        "transport retries unbounded"
    );
}

#[test]
fn work_outline_retry_delay_backs_off_to_a_ceiling() {
    let delays: Vec<u64> = (0..8)
        .map(|attempt| work_outline_retry_delay(attempt).as_secs())
        .collect();
    assert_eq!(delays, [2, 4, 8, 16, 30, 30, 30, 30]);
}

#[test]
fn subagent_watch_retry_budget_and_terminal_errors() {
    assert!(subagent_watch_terminal(&RpcError::BadParams("bad".into())));
    assert!(subagent_watch_terminal(&RpcError::UnknownMethod(
        "watch".into()
    )));
    assert!(subagent_watch_terminal(&RpcError::Failed(
        "chat not found".into()
    )));
    assert!(!subagent_watch_terminal(&RpcError::Closed));
    let mut elapsed = std::time::Duration::ZERO;
    let mut attempts = 0;
    let mut retry = mast_harness::backoff::Backoff::new(
        std::time::Duration::from_secs(2),
        std::time::Duration::from_secs(30),
    );
    while elapsed < std::time::Duration::from_secs(180) {
        elapsed += mast_harness::backoff::jittered_with(retry.next_delay_exact(), 1000);
        attempts += 1;
    }
    assert!(
        attempts <= 11,
        "too many retries in three minutes: {attempts}"
    );
}

#[test]
fn work_outline_unresolved_user_actions_total_per_space() {
    let mut state = AppState::new();
    state.record_work_outline_visible(vec!["s1".into(), "s2".into()]);
    // The fixture has one open request on w-ui.
    state.apply_work_outline_frame("s1", outline_snapshot("s1", 1, "A"));
    let mut clean = crate::work_outline::store::fixture_snapshot("s2");
    for item in &mut clean.items {
        item.rollup.unresolved_user_action_count = 0;
    }
    state.apply_work_outline_frame("s2", clean);
    let totals = state.work_outline_unresolved_user_actions();
    assert_eq!(totals.get("s1"), Some(&1));
    assert!(!totals.contains_key("s2"));
}

#[test]
fn status_light_summarizes_chats_sessions_and_loaded_requests() {
    use crate::status_light::{AppLight, summarize_state};
    let now = Utc::now();
    let mut state = AppState::new();
    state.spaces = vec![space("s1", "dev", "/p", 0)];
    state.chats = vec![chat("c-work", 0, None), chat("c-gone", 1, None)];
    state.chats[1].archived = true;
    assert_eq!(summarize_state(&state, now).light, AppLight::Idle);
    state.sessions = vec![
        session("c-work", SessionStatus::Working, 1, now),
        // An archived chat's error never lights the app.
        session("c-gone", SessionStatus::Errored, 1, now),
    ];
    assert_eq!(summarize_state(&state, now).light, AppLight::Working);
    use crate::work_outline::required_actions::fixture::{request, resolve};
    let mut snapshot = outline_snapshot("s1", 1, "A");
    let mut resolved = request("r-done", "s1", "w-ui", "c-work", "Which colour?");
    resolve(&mut resolved, 1, None);
    let mut duplicate = request("r-dup", "s1", "w-ui", "c-work", "Which colour?");
    duplicate.deduped = true;
    snapshot.user_action_requests = vec![
        request("r-ready", "s1", "w-ui", "c-work", "Ready to merge: x"),
        resolved,
        duplicate,
    ];
    state.record_work_outline_visible(vec!["s1".into()]);
    state.apply_work_outline_frame("s1", snapshot.clone());
    let summary = summarize_state(&state, now);
    assert_eq!((summary.light, summary.badge), (AppLight::Ready, 1));
    snapshot
        .user_action_requests
        .push(request("r-ask", "s1", "w-ui", "c-work", "Which colour?"));
    snapshot.revision = 2;
    state.apply_work_outline_frame("s1", snapshot);
    let summary = summarize_state(&state, now);
    assert_eq!((summary.light, summary.badge), (AppLight::Input, 2));
    // An errored chat outranks the open requests.
    state.sessions = vec![session("c-work", SessionStatus::Errored, 1, now)];
    assert_eq!(summarize_state(&state, now).light, AppLight::Error);
}

#[test]
fn a_chain_of_hand_offs_supersedes_a_chat_while_any_later_link_is_live() {
    use mast_proto::view::superseded_chat_ids;
    let mut chats = vec![chat("a", 0, None), chat("b", 1, None), chat("c", 2, None), chat("loop", 3, None)];
    chats[1].hand_off_from = Some("a".into());
    chats[2].hand_off_from = Some("b".into());
    // A lineage that points back at itself terminates and supersedes nothing live.
    chats[3].hand_off_from = Some("loop".into());
    let ids = |chats: &[Chat]| {
        let mut ids: Vec<String> = superseded_chat_ids(chats).into_iter().map(str::to_owned).collect();
        ids.sort();
        ids
    };
    assert_eq!(ids(&chats), vec!["a", "b", "loop"]);
    // The middle link archived: a is still carried on by c.
    chats[1].archived = true;
    assert_eq!(ids(&chats), vec!["a", "b", "loop"]);
    // The live end archived too: nothing is carried on any more.
    chats[2].archived = true;
    assert_eq!(ids(&chats), vec!["loop"]);
}

#[test]
fn attention_chats_quiet_a_superseded_errored_chat_but_not_a_live_one() {
    use crate::state::Indicator;
    let now = Utc::now();
    let mut state = AppState::new();
    state.chats = vec![chat("stalled", 0, None), chat("next", 1, None), chat("other", 2, None)];
    state.chats[1].hand_off_from = Some("stalled".into());
    state.sessions = vec![
        session("stalled", SessionStatus::Errored, 1, now),
        session("next", SessionStatus::Working, 1, now),
        session("other", SessionStatus::Errored, 1, now),
    ];
    let indicators: Vec<(String, Indicator)> = state
        .attention_chats(now)
        .into_iter()
        .map(|(chat, indicator)| (chat.id.clone(), indicator))
        .collect();
    assert_eq!(
        indicators,
        vec![
            ("stalled".to_owned(), Indicator::None),
            ("next".to_owned(), Indicator::Working),
            ("other".to_owned(), Indicator::Errored),
        ]
    );
}

#[test]
fn a_superseded_chat_still_waiting_on_an_answer_keeps_counting() {
    use crate::state::Indicator;
    let now = Utc::now();
    let mut state = AppState::new();
    state.chats = vec![chat("asks", 0, None), chat("next", 1, None)];
    state.chats[1].hand_off_from = Some("asks".into());
    state.sessions = vec![
        session("asks", SessionStatus::AwaitingInput, 1, now),
        session("next", SessionStatus::Working, 1, now),
    ];
    let first = state.attention_chats(now);
    assert_eq!(first[0].1, Indicator::AwaitingInput, "nobody else can give it that answer");
    assert_eq!(crate::status_light::summarize_state(&state, now).badge, 1);
}

/// Answer every request the client has sent: `WatchWorkOutline` gets the
/// scripted reply for its Space. Returns the Spaces asked for.
fn answer_outline_watches(
    runtime: &tokio::runtime::Runtime,
    requests: &mut tokio::sync::mpsc::Receiver<String>,
    replies: &tokio::sync::mpsc::Sender<String>,
    reply_for: &dyn Fn(&str) -> serde_json::Value,
) -> Vec<String> {
    let mut asked = Vec::new();
    while let Ok(frame) = requests.try_recv() {
        let request: serde_json::Value = serde_json::from_str(&frame).unwrap();
        // Artifacts and build jobs follow the same watch set; their tests answer them.
        if request["method"] == methods::WATCH_ARTIFACTS
            || request["method"] == methods::WATCH_BUILD_JOBS
        {
            continue;
        }
        assert_eq!(request["method"], methods::WATCH_WORK_OUTLINE);
        let space_id = request["params"]["spaceId"].as_str().unwrap().to_owned();
        let mut reply = reply_for(&space_id);
        reply["id"] = request["id"].clone();
        runtime.block_on(async {
            replies.send(reply.to_string()).await.unwrap();
            while replies.capacity() < replies.max_capacity() {
                tokio::task::yield_now().await;
            }
        });
        asked.push(space_id);
    }
    asked
}

#[gpui::test]
fn reconciler_watches_exactly_the_visible_live_spaces(cx: &mut gpui::TestAppContext) {
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    let _guard = runtime.enter();
    let (out, mut requests) = tokio::sync::mpsc::channel::<String>(64);
    let (replies, inbound) = tokio::sync::mpsc::channel::<String>(64);
    let state = cx.new(|_| AppState::new());
    state.update(cx, |state, cx| {
        state.set_test_engine(EngineHandle::from_test_client(RpcClient::new(out, inbound)));
        state.apply_spaces(vec![
            space("s1", "dev", "/a", 1),
            space("s2", "dev", "/b", 2),
        ]);
        // `ghost` is declared but is not a live Space: never watched.
        state.declare_work_outline_visible(vec!["s1".into(), "s2".into(), "ghost".into()], cx);
        assert_eq!(state.work_outline_tasks.len(), 2);
        // Declaring again is idempotent: no duplicate tasks.
        state.declare_work_outline_visible(vec!["s1".into(), "s2".into(), "ghost".into()], cx);
        assert_eq!(state.work_outline_tasks.len(), 2);
    });
    cx.run_until_parked();
    let item = |space_id: &str| serde_json::json!({ "item": outline_snapshot(space_id, 1, "A") });
    let asked = answer_outline_watches(&runtime, &mut requests, &replies, &|id| item(id));
    let mut asked = asked;
    asked.sort();
    assert_eq!(asked, ["s1", "s2"]);
    cx.run_until_parked();
    state.read_with(cx, |state, _| {
        assert_eq!(outline_titles(state, "s1").as_deref(), Some("A"));
        assert_eq!(outline_titles(state, "s2").as_deref(), Some("A"));
    });

    // A Space disappears: its task and snapshot drop; the other stays.
    state.update(cx, |state, cx| {
        state.apply_spaces(vec![space("s1", "dev", "/a", 1)]);
        state.reconcile_work_outline_watches(cx);
        assert_eq!(state.work_outline_tasks.keys().collect::<Vec<_>>(), ["s1"]);
        assert!(outline_titles(state, "s2").is_none());
        assert_eq!(outline_titles(state, "s1").as_deref(), Some("A"));
    });

    // Hiding the Outline stops every watch and clears the store.
    state.update(cx, |state, cx| {
        state.declare_work_outline_visible(vec![], cx);
        assert!(state.work_outline_tasks.is_empty());
        assert!(outline_titles(state, "s1").is_none());
    });
}

/// Designating the selected chat as the Mast Manager watches every Space (its
/// Item pane lists them all); clearing it goes back to the chat's own Space.
#[gpui::test]
fn the_mast_manager_designation_reconciles_the_outline_watches(cx: &mut gpui::TestAppContext) {
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    let _guard = runtime.enter();
    let (out, _requests) = tokio::sync::mpsc::channel::<String>(64);
    let (_replies, inbound) = tokio::sync::mpsc::channel::<String>(64);
    let state = cx.new(|_| AppState::new());
    state.update(cx, |state, cx| {
        state.set_test_engine(EngineHandle::from_test_client(RpcClient::new(out, inbound)));
        state.apply_spaces(vec![space("s1", "dev", "/a", 1), space("s2", "dev", "/b", 2)]);
        let mut manager = chat("c1", 1, None);
        manager.space_id = Some("s1".into());
        state.chats = vec![manager];
        state.selected_chat = Some("c1".into());
        state.reconcile_work_outline_watches(cx);
        assert_eq!(state.work_outline_tasks.keys().collect::<Vec<_>>(), ["s1"]);

        state.set_mast_manager("c1", cx);
        let mut keys: Vec<_> = state.work_outline_tasks.keys().cloned().collect();
        keys.sort();
        assert_eq!(keys, ["s1", "s2"]);

        state.clear_mast_manager(cx);
        assert_eq!(state.work_outline_tasks.keys().collect::<Vec<_>>(), ["s1"]);
    });
}

/// `WatchArtifacts` follows the Work Outline watch set; frames land in
/// the artifact store; `unknown method` marks the Space unsupported and
/// is terminal; hiding the Outline drops tasks and snapshots.
#[gpui::test]
fn artifact_watches_follow_the_outline_set(cx: &mut gpui::TestAppContext) {
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    let _guard = runtime.enter();
    let (out, mut requests) = tokio::sync::mpsc::channel::<String>(64);
    let (replies, inbound) = tokio::sync::mpsc::channel::<String>(64);
    let state = cx.new(|_| AppState::new());
    state.update(cx, |state, cx| {
        state.set_test_engine(EngineHandle::from_test_client(RpcClient::new(out, inbound)));
        state.apply_spaces(vec![
            space("s1", "dev", "/a", 1),
            space("s2", "dev", "/b", 2),
        ]);
        state.declare_work_outline_visible(vec!["s1".into(), "s2".into()], cx);
        assert_eq!(state.artifact_tasks.len(), 2);
    });
    cx.run_until_parked();
    let mut asked = Vec::new();
    while let Ok(frame) = requests.try_recv() {
        let request: serde_json::Value = serde_json::from_str(&frame).unwrap();
        if request["method"] != methods::WATCH_ARTIFACTS {
            continue;
        }
        let space_id = request["params"]["spaceId"].as_str().unwrap().to_owned();
        let mut reply = if space_id == "s1" {
            serde_json::json!({ "item": {
                "spaceId": "s1",
                "revision": 1,
                "artifacts": [{
                    "id": "0123456789abcdef0123456789abcdef",
                    "spaceId": "s1",
                    "deviceId": "dev",
                    "workItemId": "w-api",
                    "title": "Plan",
                    "kind": "markdown",
                    "folder": "api",
                    "storedPath": "/a/.zeron/artifacts/api/plan.md",
                    "currentRevision": 1,
                    "revisions": [{ "id": 1, "note": "first" }],
                    "pinnedAsPlan": true,
                    "createdAt": 1,
                    "updatedAt": 1
                }]
            }})
        } else {
            serde_json::json!({ "err": "unknown method: WatchArtifacts" })
        };
        reply["id"] = request["id"].clone();
        runtime.block_on(async {
            replies.send(reply.to_string()).await.unwrap();
            while replies.capacity() < replies.max_capacity() {
                tokio::task::yield_now().await;
            }
        });
        asked.push(space_id);
    }
    asked.sort();
    assert_eq!(asked, ["s1", "s2"]);
    cx.run_until_parked();
    state.read_with(cx, |state, _| {
        let plan = state
            .artifacts()
            .plan_of("s1", "w-api")
            .map(|a| a.title.clone());
        assert_eq!(plan.as_deref(), Some("Plan"));
        assert!(matches!(
            state.artifacts().load("s2"),
            crate::artifacts::ArtifactsLoad::Unsupported
        ));
    });
    state.update(cx, |state, cx| {
        state.apply_spaces(vec![space("s1", "dev", "/a", 1)]);
        state.reconcile_work_outline_watches(cx);
        assert_eq!(state.artifact_tasks.keys().collect::<Vec<_>>(), ["s1"]);
        assert!(state.artifacts().snapshot("s1").is_some());
        state.declare_work_outline_visible(vec![], cx);
        assert!(state.artifact_tasks.is_empty());
        assert!(state.artifacts().snapshot("s1").is_none());
        // A frame for an unwatched Space is dropped.
        assert!(!state.apply_artifacts_frame(
            "s1",
            mast_proto::ArtifactsSnapshot {
                space_id: "s1".into(),
                ..Default::default()
            }
        ));
    });
}

#[gpui::test]
fn selected_chat_space_is_watched_without_the_overview(cx: &mut gpui::TestAppContext) {
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    let _guard = runtime.enter();
    let (out, _requests) = tokio::sync::mpsc::channel::<String>(64);
    let (_replies, inbound) = tokio::sync::mpsc::channel::<String>(64);
    let state = cx.new(|_| AppState::new());
    let watched = |state: &AppState| {
        let mut keys: Vec<_> = state.work_outline_tasks.keys().cloned().collect();
        keys.sort();
        keys
    };
    state.update(cx, |state, cx| {
        state.set_test_engine(EngineHandle::from_test_client(RpcClient::new(out, inbound)));
        state.apply_spaces(vec![
            space("s1", "dev", "/a", 1),
            space("s2", "dev", "/b", 2),
        ]);
        let mut in_s1 = chat("c1", 1, None);
        in_s1.space_id = Some("s1".into());
        let mut in_s2 = chat("c2", 2, None);
        in_s2.space_id = Some("s2".into());
        state.apply_chats(vec![in_s1, in_s2, chat("loose", 3, None)]);
        assert!(state.work_outline_tasks.is_empty());

        // No Overview yet: selecting a Chat watches its Space, and a
        // frame for it is accepted.
        state.select_chat(Some("c1".into()), cx);
        assert_eq!(watched(state), ["s1"]);
        assert!(state.apply_work_outline_frame("s1", outline_snapshot("s1", 1, "A")));
        assert!(!state.apply_work_outline_frame("s2", outline_snapshot("s2", 1, "A")));

        // The Overview's declaration is unioned, not clobbered.
        state.declare_work_outline_visible(vec!["s2".into()], cx);
        assert_eq!(watched(state), ["s1", "s2"]);
        state.declare_work_outline_visible(vec![], cx);
        assert_eq!(watched(state), ["s1"]);
        assert_eq!(outline_titles(state, "s1").as_deref(), Some("A"));

        // Switching Chats follows the selection; a Chat without a Space
        // (or no selection) watches nothing beyond the declared set.
        state.select_chat(Some("c2".into()), cx);
        assert_eq!(watched(state), ["s2"]);
        state.select_chat(Some("loose".into()), cx);
        assert!(state.work_outline_tasks.is_empty());
    });
}

#[gpui::test]
fn cxless_visibility_declaration_reconciles_through_the_captured_runtime(
    cx: &mut gpui::TestAppContext,
) {
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    let _guard = runtime.enter();
    let (out, mut requests) = tokio::sync::mpsc::channel::<String>(64);
    let (replies, inbound) = tokio::sync::mpsc::channel::<String>(64);
    let state = cx.new(|_| AppState::new());
    state.update(cx, |state, cx| {
        state.set_test_engine(EngineHandle::from_test_client(RpcClient::new(out, inbound)));
        state.work_outline_runtime = Some(WorkOutlineRuntime {
            state: cx.weak_entity(),
            app: cx.to_async(),
        });
        state.apply_spaces(vec![space("s1", "dev", "/a", 1)]);
        // The stable, cx-less entry point the presentation layer uses.
        state.set_work_outline_visible(vec!["s1".into()]);
        assert!(state.work_outline_tasks.is_empty(), "deferred, not inline");
    });
    cx.run_until_parked();
    state.read_with(cx, |state, _| assert_eq!(state.work_outline_tasks.len(), 1));
    let asked = answer_outline_watches(
        &runtime,
        &mut requests,
        &replies,
        &|_| serde_json::json!({ "err": "unknown method: WatchWorkOutline" }),
    );
    assert_eq!(asked, ["s1"]);
    cx.run_until_parked();
    state.read_with(cx, |state, _| {
        assert!(matches!(
            state.work_outline("s1"),
            crate::work_outline::WorkOutlineLoad::Unsupported
        ));
    });
}

#[test]
fn projectless_preference_survives_restart_and_space_refreshes() {
    let dir = tempfile::tempdir().unwrap();
    let defaults = crate::settings::composer::ComposerDefaults {
        device: Some("remote".into()),
        // Older versions kept a stale project alongside the opt-out.
        project: Some("old-project".into()),
        no_project: true,
        ..Default::default()
    };
    defaults.save(dir.path()).unwrap();
    let mut state = AppState::new();
    state.restore_composer_target(&crate::settings::composer::ComposerDefaults::load(
        dir.path(),
    ));
    for spaces in [
        vec![],
        vec![space("s1", "remote", "/a", 1)],
        vec![],
        vec![space("s2", "other", "/b", 2)],
    ] {
        state.apply_spaces(spaces);
        assert!(state.no_project);
        assert!(state.selected_space.is_none());
        assert!(state.selected_space_row().is_none());
        assert_eq!(state.effective_device_id().as_deref(), Some("remote"));
    }
}

#[gpui::test]
fn projectless_selection_clears_project_and_survives_device_switch(cx: &mut gpui::TestAppContext) {
    let state = cx.new(|_| AppState::new());
    state.update(cx, |state, cx| {
        state.apply_spaces(vec![
            space("s1", "dev", "/a", 1),
            space("s2", "remote", "/b", 2),
        ]);
        state.select_space(Some("s1".into()), cx);
        state.select_space(None, cx);
        assert!(state.selected_space.is_none());
        state.select_device("remote".into(), cx);
        assert!(state.no_project);
        assert!(state.selected_space.is_none());
        assert_eq!(state.effective_device_id().as_deref(), Some("remote"));
        state.select_space(Some("s2".into()), cx);
        assert!(!state.no_project);
        assert_eq!(state.selected_space_row().unwrap().id, "s2");
        state.selected_device = Some("dev".into());
        state.select_space(None, cx);
        assert_eq!(state.effective_device_id().as_deref(), Some("remote"));
        state.select_space(Some("s2".into()), cx);
        state.select_device("empty-device".into(), cx);
        assert!(state.selected_space.is_none());
        assert_eq!(state.effective_device_id().as_deref(), Some("empty-device"));
    });
}

#[test]
fn chats_in_space_filters_and_orders() {
    let mut state = AppState::new();
    state.apply_spaces(vec![space("s1", "dev", "/a", 1)]);
    let mut in_space_new = chat("new", 5, None);
    in_space_new.space_id = Some("s1".into());
    let mut in_space_old = chat("old", 1, Some(50)); // active but created first
    in_space_old.space_id = Some("s1".into());
    let mut other = chat("other", 2, None);
    other.space_id = Some("s2".into());
    let mut archived = chat("gone", 0, None);
    archived.space_id = Some("s1".into());
    archived.archived = true;
    let dangling = chat("dangling", 3, None); // no space id
    state.apply_chats(vec![in_space_new, in_space_old, other, archived, dangling]);
    let ids: Vec<&str> = state
        .chats_in_space("s1")
        .iter()
        .map(|c| c.id.as_str())
        .collect();
    assert_eq!(ids, ["old", "new"]);
    // The overview shows every live-space chat (idle included) PLUS
    // project-less chats (first-class since the project selectors);
    // chats of unknown spaces stay hidden. Completed ("old") outranks
    // idle ("new"/"dangling").
    let now = Utc::now();
    let overview: Vec<&str> = state
        .overview_chats(now)
        .iter()
        .map(|(_, c)| c.id.as_str())
        .collect();
    assert_eq!(overview, ["old", "new", "dangling"]);
}

#[test]
fn apply_chats_drops_vanished_selection() {
    let mut state = AppState::new();
    state.apply_chats(vec![chat("a", 0, None), chat("b", 1, None)]);
    state.selected_chat = Some("a".into());
    state.transcript = vec![];
    state.apply_chats(vec![chat("b", 1, None)]);
    assert_eq!(state.selected_chat, None);
    // Still-present selection survives.
    state.selected_chat = Some("b".into());
    state.apply_chats(vec![chat("b", 1, None), chat("c", 2, None)]);
    assert_eq!(state.selected_chat.as_deref(), Some("b"));
}

#[test]
fn a_provisional_manager_chat_is_in_no_session_list() {
    let mut state = AppState::new();
    let mut provisional = chat("provisional", 1, None);
    provisional.standing_role_successor = Some("provisional:manager:project".into());
    state.apply_chats(vec![chat("ordinary", 0, None), provisional]);
    let visible: Vec<&str> = state.visible_chats().map(|c| c.id.as_str()).collect();
    assert_eq!(visible, ["ordinary"]);
    let overview: Vec<&str> = state
        .overview_chats(Utc::now())
        .iter()
        .map(|(_, c)| c.id.as_str())
        .collect();
    assert_eq!(overview, ["ordinary"]);
    assert!(
        state.chats.iter().any(|c| c.id == "provisional"),
        "still known by id, so its assignment never reads as missing"
    );
}

#[test]
fn open_pane_follows_standing_role_rotation_to_the_current_chat() {
    let mut state = AppState::new();
    let mut first = chat("first", 0, None);
    first.archived = true;
    first.standing_role_successor = Some("second".into());
    let mut second = chat("second", 1, None);
    second.standing_role_successor = Some("third".into());
    state.apply_chats(vec![first, second, chat("third", 2, None)]);
    state.selected_chat = Some("first".into());
    assert_eq!(state.standing_role_selection_target().as_deref(), Some("third"));
    state.selected_chat = Some("second".into());
    assert_eq!(state.standing_role_selection_target(), None);
    state.selected_chat = Some("third".into());
    assert_eq!(state.standing_role_selection_target(), None);
    state.selected_chat = None;
    assert_eq!(state.standing_role_selection_target(), None);
    assert!(state.visible_chats().any(|chat| chat.id == "second"));
    assert!(
        state
            .overview_chats_with_archived(Utc::now(), true)
            .iter()
            .any(|(_, c)| c.id == "second")
    );
}

#[gpui::test]
fn chats_frame_moves_an_open_pane_to_the_role_successor(cx: &mut gpui::TestAppContext) {
    let state = cx.new(|_| AppState::new());
    state.update(cx, |state, cx| {
        state.apply_chats_frame(vec![chat("first", 0, None), chat("second", 1, None)], cx);
        state.select_chat(Some("first".into()), cx);
        let revision = state.transcript_revision;
        // The same frame a rotation produces: the predecessor is archived
        // and points at its successor.
        let mut first = chat("first", 0, None);
        first.archived = true;
        first.standing_role_successor = Some("second".into());
        state.apply_chats_frame(vec![first, chat("second", 1, None)], cx);
        assert_eq!(state.selected_chat.as_deref(), Some("second"));
        assert_ne!(state.transcript_revision, revision, "transcript was swapped, not kept");
        assert!(!state.transcript_replayed);
        // A frame that changes nothing about the role keeps the pane put.
        let revision = state.transcript_revision;
        state.apply_chats_frame(vec![chat("second", 1, None)], cx);
        assert_eq!(state.selected_chat.as_deref(), Some("second"));
        assert_eq!(state.transcript_revision, revision);
    });
}

#[gpui::test]
fn open_pane_resubscribes_its_transcript_to_the_role_successor(cx: &mut gpui::TestAppContext) {
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    let _guard = runtime.enter();
    let (out, mut requests) = tokio::sync::mpsc::channel::<String>(64);
    let (_replies, inbound) = tokio::sync::mpsc::channel::<String>(64);
    let state = cx.new(|_| AppState::new());
    state.update(cx, |state, cx| {
        state.set_test_engine(EngineHandle::from_test_client(mast_rpc::RpcClient::new(out, inbound)));
        state.apply_chats_frame(vec![chat("first", 0, None), chat("second", 1, None)], cx);
        state.select_chat(Some("first".into()), cx);
    });
    cx.run_until_parked();
    let watched = |requests: &mut tokio::sync::mpsc::Receiver<String>| {
        let mut chats = Vec::new();
        while let Ok(frame) = requests.try_recv() {
            let request: serde_json::Value = serde_json::from_str(&frame).unwrap();
            if request["method"] == methods::WATCH_DOC_MESSAGES {
                chats.push(request["params"]["chatId"].as_str().unwrap().to_owned());
            }
        }
        chats
    };
    assert_eq!(watched(&mut requests), ["first"]);

    // The rotation frame arrives over the chats watch.
    state.update(cx, |state, cx| {
        let mut first = chat("first", 0, None);
        first.archived = true;
        first.standing_role_successor = Some("second".into());
        state.apply_chats_frame(vec![first, chat("second", 1, None)], cx);
    });
    cx.run_until_parked();
    assert_eq!(watched(&mut requests), ["second"], "the pane subscribes to the successor, not the predecessor");
    state.read_with(cx, |state, _| {
        assert_eq!(state.selected_chat.as_deref(), Some("second"));
        assert!(state.transcript_task.is_some(), "a live transcript watch is attached");
    });
}

#[test]
fn optimistic_chat_title_updates_every_shared_consumer_and_can_roll_back() {
    let mut state = AppState::new();
    let mut row = chat("a", 0, None);
    row.title = Some("Old name".into());
    state.apply_chats(vec![row]);

    let previous = state
        .replace_chat_title("a", Some("Specific new name".into()))
        .expect("chat exists");
    assert_eq!(previous.as_deref(), Some("Old name"));
    assert_eq!(
        state
            .chats
            .iter()
            .find(|chat| chat.id == "a")
            .unwrap()
            .title
            .as_deref(),
        Some("Specific new name")
    );

    state.replace_chat_title("a", previous);
    assert_eq!(
        state
            .chats
            .iter()
            .find(|chat| chat.id == "a")
            .unwrap()
            .title
            .as_deref(),
        Some("Old name")
    );
    assert!(
        state
            .replace_chat_title("missing", Some("No-op".into()))
            .is_none()
    );
}

#[test]
fn apply_chat_config_stamps_the_row() {
    let mut state = AppState::new();
    state.apply_chats(vec![chat("a", 0, None), chat("b", 1, None)]);
    let config = mast_proto::ChatConfig {
        approval_rules: false,
        harness: HarnessId::ClaudeCode,
        model: Some("claude-fable-5".into()),
        reasoning: Some(mast_proto::ReasoningLevel::XHigh),
        model_options: serde_json::Map::new(),
        sandbox: mast_proto::SandboxLevel::WorkspaceWrite,
        auto_approve: false,
    };
    state.apply_chat_config("a", config.clone());
    assert_eq!(
        state.chats.iter().find(|c| c.id == "a").unwrap().config,
        Some(config)
    );
    assert!(
        state
            .chats
            .iter()
            .find(|c| c.id == "b")
            .unwrap()
            .config
            .is_none()
    );
    // Unknown chat: no-op, no panic.
    state.apply_chat_config(
        "missing",
        mast_proto::ChatConfig {
            approval_rules: false,
            harness: HarnessId::ClaudeCode,
            model: None,
            reasoning: None,
            model_options: serde_json::Map::new(),
            sandbox: mast_proto::SandboxLevel::WorkspaceWrite,
            auto_approve: false,
        },
    );
}

#[test]
fn visible_chats_filters_archived() {
    let mut state = AppState::new();
    let mut archived = chat("a", 0, Some(99));
    archived.archived = true;
    state.apply_chats(vec![archived, chat("b", 1, None)]);
    let visible: Vec<&str> = state.visible_chats().map(|c| c.id.as_str()).collect();
    assert_eq!(visible, ["b"]);
}

#[test]
fn visible_chats_hide_spawned_children() {
    let now = Utc::now();
    let mut state = AppState::new();
    let mut child = chat("child", 0, Some(1));
    child.parent_chat_id = Some("parent".into());
    state.apply_chats(vec![child, chat("parent", 1, Some(2))]);
    let visible: Vec<&str> = state.visible_chats().map(|c| c.id.as_str()).collect();
    assert_eq!(visible, ["parent"]);
    // The sidebar list and jump slots follow the same rule.
    let rows: Vec<&str> = state
        .sidebar_chats(now, None)
        .into_iter()
        .map(|(_, c)| c.id.as_str())
        .collect();
    assert_eq!(rows, ["parent"]);
    // The child row itself is still addressable (deep links, tabs).
    assert!(state.chats.iter().any(|c| c.id == "child"));
}

#[test]
fn side_chats_never_take_a_sidebar_row() {
    let now = Utc::now();
    let mut state = AppState::new();
    let mut side = chat("side", 0, Some(3));
    side.side_of = Some("main".into());
    let mut archived_side = chat("old-side", 1, Some(2));
    archived_side.side_of = Some("main".into());
    archived_side.archived = true;
    state.apply_chats(vec![side, archived_side, chat("main", 2, Some(1))]);
    let visible: Vec<&str> = state.visible_chats().map(|c| c.id.as_str()).collect();
    assert_eq!(visible, ["main"]);
    let rows: Vec<&str> = state
        .sidebar_chats(now, None)
        .into_iter()
        .map(|(_, c)| c.id.as_str())
        .collect();
    assert_eq!(rows, ["main"]);
    let with_archived: Vec<&str> = state
        .overview_chats_with_archived(now, true)
        .into_iter()
        .map(|(_, c)| c.id.as_str())
        .collect();
    assert_eq!(with_archived, ["main"]);
    assert!(crate::settings::archived::archived_chats(&state.chats).is_empty());
}

#[test]
fn jump_slots_count_the_rows_the_sidebar_draws() {
    let now = Utc::now();
    let mut state = AppState::new();
    let mut in_space = chat("a", 0, Some(3));
    in_space.space_id = Some("s1".into());
    let mut other_space = chat("b", 1, Some(2));
    other_space.space_id = Some("s2".into());
    let mut archived = chat("gone", 2, Some(1));
    archived.space_id = Some("s1".into());
    archived.archived = true;
    state.apply_spaces(vec![
        space("s1", "d1", "/tmp/s1", 0),
        space("s2", "d1", "/tmp/s2", 1),
    ]);
    state.apply_chats(vec![in_space, other_space, archived]);

    // The archived row is not in the active list, so no slot reaches it.
    let order: Vec<&str> = state
        .sidebar_chats(now, None)
        .iter()
        .map(|(_, c)| c.id.as_str())
        .collect();
    assert_eq!(order.len(), 2);
    assert!(!order.contains(&"gone"));

    // A project filter renumbers: the visible rows only.
    let filtered: Vec<&str> = state
        .sidebar_chats(now, Some("s2"))
        .iter()
        .map(|(_, c)| c.id.as_str())
        .collect();
    assert_eq!(filtered, ["b"]);
}

#[test]
fn the_mast_manager_leaves_the_sidebar_lists() {
    let now = Utc::now();
    let mut state = AppState::new();
    state.apply_chats(vec![chat("pa", 0, Some(2)), chat("b", 1, Some(1))]);
    state
        .mast_manager
        .apply(mast_proto::MastManagerReply {
            assistant: Some(mast_proto::MastManagerDesignation::for_chat(&state.chats[0], 0)),
            enabled: None,
        });
    let rows: Vec<&str> = state
        .sidebar_chats(now, None)
        .iter()
        .map(|(_, c)| c.id.as_str())
        .collect();
    assert_eq!(rows, ["b"]);
    assert!(state.overview_chats(now).iter().any(|(_, c)| c.id == "pa"));
}

#[test]
fn a_scheduled_task_assistant_opens_its_latest_run() {
    let now = Utc::now();
    let mut state = AppState::new();
    let run = |id: &str, ix: i64, created: i64| {
        let mut c = chat(id, ix, Some(ix));
        c.scheduled_task_info = Some(mast_proto::ScheduledChat {
            task_id: "briefing".into(),
            task_name: "Briefing".into(),
            run_id: id.into(),
            session_created_at: Some(created),
            ..Default::default()
        });
        c
    };
    state.apply_chats(vec![
        run("old", 0, 1),
        run("new", 1, 2),
        chat("b", 2, Some(0)),
    ]);
    state
        .mast_manager
        .apply(mast_proto::MastManagerReply {
            assistant: Some(mast_proto::MastManagerDesignation::for_chat(&state.chats[0], 0)),
            enabled: None,
        });
    assert_eq!(
        state
            .mast_manager
            .current(&state.chats)
            .map(|c| c.id.as_str()),
        Some("new")
    );
    assert!(state.is_mast_manager("new"));
    let rows: Vec<&str> = state
        .sidebar_chats(now, None)
        .iter()
        .map(|(_, c)| c.id.as_str())
        .collect();
    assert_eq!(rows, ["b"]);
}

#[test]
fn an_assistant_designated_on_an_imported_run_leaves_the_sidebar_after_the_merge() {
    let now = Utc::now();
    let mut state = AppState::new();
    let run = |id: &str, ix: i64, task: &str, legacy: Option<&str>| {
        let mut c = chat(id, ix, Some(ix));
        c.scheduled_task_info = Some(mast_proto::ScheduledChat {
            task_id: task.into(),
            task_name: "Routine".into(),
            run_id: id.into(),
            session_created_at: Some(ix),
            legacy_task_id: legacy.map(Into::into),
            ..Default::default()
        });
        c
    };
    let imported = run("imported", 0, "legacy", None);
    state.apply_chats(vec![imported.clone(), chat("b", 2, Some(0))]);
    state.mast_manager.apply(mast_proto::MastManagerReply {
        assistant: Some(mast_proto::MastManagerDesignation::for_chat(&imported, 0)),
        enabled: None,
    });
    // The engine merges the imported run into its native task, which then runs again.
    state.apply_chats(vec![
        run("imported", 0, "native", Some("legacy")),
        run("native-run", 1, "native", None),
        chat("b", 2, Some(0)),
    ]);
    assert!(state.is_mast_manager("native-run"));
    let rows: Vec<&str> = state
        .sidebar_chats(now, None)
        .iter()
        .map(|(_, c)| c.id.as_str())
        .collect();
    assert_eq!(rows, ["b"], "the assistant section is its only place");
}

#[test]
fn archive_shortcut_only_targets_an_open_active_chat() {
    let mut state = AppState::new();
    let mut archived = chat("a", 0, None);
    archived.archived = true;
    state.apply_chats(vec![archived, chat("b", 1, None)]);
    // No chat open: nothing to archive.
    assert_eq!(state.archivable_selected_chat(), None);
    // The open active chat is the target.
    state.selected_chat = Some("b".into());
    assert_eq!(state.archivable_selected_chat(), Some("b"));
    // An already archived chat stays put — the shortcut never unarchives.
    state.selected_chat = Some("a".into());
    assert_eq!(state.archivable_selected_chat(), None);
}

#[test]
fn echoes_show_until_doc_frame_confirms() {
    let mut state = AppState::new();
    state.selected_chat = Some("c1".into());
    let echo = SessionMessageEntry {
        id: "m1".into(),
        role: mast_doc::MessageRole::User,
        parts: vec![],
        created_at: 0,
        device_id: "local".into(),
        status: None,
        continuation_of: None,
    };
    state.push_echo("c1", echo.clone());
    // Duplicate pushes dedupe.
    state.push_echo("c1", echo.clone());
    assert_eq!(state.pending_echoes().len(), 1);
    // Frames without the id keep the echo.
    state.apply_transcript(vec![]);
    assert_eq!(state.pending_echoes().len(), 1);
    // The confirming frame prunes it.
    state.apply_transcript(vec![SessionMessageEntry {
        id: "m1".into(),
        ..echo.clone()
    }]);
    assert!(state.pending_echoes().is_empty());
    // Failure path: explicit removal.
    state.push_echo(
        "c1",
        SessionMessageEntry {
            id: "m2".into(),
            ..echo.clone()
        },
    );
    state.remove_echo("c1", "m2");
    assert!(state.pending_echoes().is_empty());
    // Echoes are per chat.
    state.push_echo(
        "other",
        SessionMessageEntry {
            id: "m3".into(),
            ..echo
        },
    );
    assert!(state.pending_echoes().is_empty());
}

#[test]
fn transcript_replay_barrier_requires_the_opening_reset() {
    let mut state = AppState::new();
    assert!(!state.transcript_replayed);

    state
        .apply_transcript_frame(TranscriptFrame::Delta {
            upsert: Vec::new(),
            append: Vec::new(),
            remove: Vec::new(),
            count: 0,
        })
        .expect("empty delta");
    assert!(!state.transcript_replayed);

    state
        .apply_transcript_frame(TranscriptFrame::Reset { reset: Vec::new() })
        .expect("empty reset");
    assert!(state.transcript_replayed);
}

#[test]
fn gate_phases() {
    let user = UserProfile {
        id: "u".into(),
        email: "w@example.com".into(),
        name: None,
    };
    assert_eq!(
        gate_phase(&ConnectionStatus::Connecting, None, None),
        GatePhase::Loading
    );
    assert_eq!(
        gate_phase(&ConnectionStatus::Failed("boom".into()), None, None),
        GatePhase::Failed("boom".into())
    );
    assert_eq!(
        gate_phase(
            &ConnectionStatus::Ready,
            Some(WorkspaceScope::Local),
            Some(&AuthState::SignedOut),
        ),
        GatePhase::Ready
    );
    assert_eq!(
        gate_phase(
            &ConnectionStatus::Ready,
            Some(WorkspaceScope::Synced),
            Some(&AuthState::SignedOut),
        ),
        GatePhase::SignIn
    );
    assert_eq!(
        gate_phase(
            &ConnectionStatus::Ready,
            Some(WorkspaceScope::Synced),
            Some(&AuthState::SignedIn {
                user: user.clone(),
                org_id: None
            })
        ),
        GatePhase::Ready
    );
    // No org yet → org gate.
    assert_eq!(
        gate_phase(
            &ConnectionStatus::Ready,
            Some(WorkspaceScope::Synced),
            Some(&AuthState::NeedsOrganization { user })
        ),
        GatePhase::OrgGate
    );
}

#[test]
fn auth_changes_do_not_change_a_local_runtime_scope_or_watches() {
    let mut state = AppState::new();
    state.workspace_scope = Some(WorkspaceScope::Local);
    state.watch_tasks.push(Task::ready(()));

    state.apply_auth(AuthState::NeedsOrganization {
        user: UserProfile {
            id: "u".into(),
            email: "w@example.com".into(),
            name: None,
        },
    });
    assert_eq!(state.workspace_scope, Some(WorkspaceScope::Local));
    assert_eq!(state.watch_tasks.len(), 1);

    state.apply_auth(AuthState::SignedIn {
        user: UserProfile {
            id: "u".into(),
            email: "w@example.com".into(),
            name: None,
        },
        org_id: Some("org-1".into()),
    });
    assert_eq!(state.workspace_scope, Some(WorkspaceScope::Local));
    assert_eq!(state.watch_tasks.len(), 1);
}

#[test]
fn auth_frames_parse_both_wire_shapes() {
    // Proto shape.
    let proto = serde_json::json!({ "state": "signedOut" });
    assert_eq!(parse_auth_state(&proto), Some(AuthState::SignedOut));
    // Engine shape (`_tag`, PascalCase, orgId).
    let engine = serde_json::json!({
        "_tag": "SignedIn",
        "user": { "id": "u1", "email": "w@example.com" },
        "orgId": "org-1",
    });
    let Some(AuthState::SignedIn { user, org_id }) = parse_auth_state(&engine) else {
        panic!("expected SignedIn");
    };
    assert_eq!(user.email, "w@example.com");
    assert_eq!(org_id.as_deref(), Some("org-1"));
    let needs = serde_json::json!({
        "_tag": "NeedsOrganization",
        "user": { "id": "u1", "email": "w@example.com", "name": "W" },
    });
    assert!(matches!(
        parse_auth_state(&needs),
        Some(AuthState::NeedsOrganization { .. })
    ));
    // Garbage → None (frame dropped, not a crash).
    assert_eq!(
        parse_auth_state(&serde_json::json!({ "_tag": "Wat" })),
        None
    );
    assert_eq!(parse_auth_state(&serde_json::json!(42)), None);
}

fn chat_with_cwd(id: &str, created_min: i64, cwd: Option<&str>) -> Chat {
    let mut c = chat(id, created_min, None);
    c.cwd = cwd.map(str::to_string);
    c
}

#[test]
fn project_labels_from_cwd() {
    assert_eq!(project_label(Some("/home/w/dev/zeron")), "zeron");
    assert_eq!(project_label(Some("/home/w/dev/zeron/")), "zeron");
    assert_eq!(project_label(None), "No project");
    assert_eq!(project_label(Some("~")), "No project");
    assert_eq!(project_label(Some("~/")), "No project");
    assert_eq!(project_label(Some("   ")), "No project");
    assert_eq!(project_label(Some("/")), "/");
}

#[test]
fn grouped_sidebar_preserves_recency_order() {
    // Input is sidebar-sorted (most recent first).
    let chats = [
        chat_with_cwd("a", 9, Some("/dev/zeron")),
        chat_with_cwd("b", 8, Some("/dev/zed")),
        chat_with_cwd("c", 7, Some("/dev/zeron")),
        chat_with_cwd("d", 6, None),
    ];
    let groups = group_chats(chats.iter());
    let labels: Vec<&str> = groups.iter().map(|g| g.label.as_str()).collect();
    // Groups ordered by their most recent chat; rows keep order.
    assert_eq!(labels, ["zeron", "zed", "No project"]);
    let zeron_ids: Vec<&str> = groups[0].chats.iter().map(|c| c.id.as_str()).collect();
    assert_eq!(zeron_ids, ["a", "c"]);
    assert!(group_chats(std::iter::empty()).is_empty());
}

#[test]
fn relative_times_match_zeron_format() {
    let now = Utc::now();
    let ago = |secs: i64| now - chrono::Duration::seconds(secs);
    assert_eq!(format_time_ago(ago(0), now), "now");
    assert_eq!(format_time_ago(ago(59), now), "now");
    assert_eq!(format_time_ago(ago(60), now), "1m");
    assert_eq!(format_time_ago(ago(59 * 60), now), "59m");
    assert_eq!(format_time_ago(ago(60 * 60), now), "1h");
    assert_eq!(format_time_ago(ago(23 * 3600 + 3599), now), "23h");
    assert_eq!(format_time_ago(ago(24 * 3600), now), "1d");
    assert_eq!(format_time_ago(ago(6 * 86400), now), "6d");
    assert_eq!(format_time_ago(ago(7 * 86400), now), "1w");
    assert_eq!(format_time_ago(ago(30 * 86400), now), "4w");
    assert_eq!(format_time_ago(ago(35 * 86400), now), "1mo");
    assert_eq!(format_time_ago(ago(400 * 86400), now), "1y");
    // Clock skew (future timestamps) clamps to "now".
    assert_eq!(
        format_time_ago(now + chrono::Duration::hours(2), now),
        "now"
    );
}

#[test]
fn chat_location_joins_project_and_branch() {
    let mut c = chat_with_cwd("x", 1, Some("/home/w/dev/soccertcg"));
    c.branch = Some("zeron/rebalance".into());
    assert_eq!(
        chat_location(&c).as_deref(),
        Some("soccertcg · zeron/rebalance")
    );
    c.branch = None;
    assert_eq!(chat_location(&c).as_deref(), Some("soccertcg"));
    c.cwd = None;
    c.branch = Some("main".into());
    assert_eq!(chat_location(&c).as_deref(), Some("main"));
    c.branch = Some("   ".into());
    assert_eq!(chat_location(&c), None);
    c.branch = None;
    assert_eq!(chat_location(&c), None);
}

#[test]
fn org_gate_reducers() {
    assert!(org_name_valid("Acme"));
    assert!(org_name_valid("  padded  "));
    assert!(!org_name_valid(""));
    assert!(!org_name_valid("   "));
    assert!(!org_name_valid(&"x".repeat(65)));

    let rows = parse_orgs(&serde_json::json!({ "orgs": [
        { "id": "m2", "organizationId": "o2", "name": "beta" },
        { "id": "m1", "organizationId": "o1", "name": "Alpha" },
        { "id": "m3", "organizationId": "o1", "name": "Alpha" },
    ]}));
    assert_eq!(rows.len(), 3);
    let sorted = sort_memberships(rows);
    let names: Vec<&str> = sorted.iter().map(|o| o.name.as_str()).collect();
    assert_eq!(
        names,
        ["Alpha", "beta"],
        "case-insensitive sort + dedupe by org id"
    );
    // Bare-array replies parse too; garbage yields empty.
    assert_eq!(
        parse_orgs(&serde_json::json!([{ "id": "m", "organizationId": "o", "name": "n" }])).len(),
        1
    );
    assert!(parse_orgs(&serde_json::json!("nope")).is_empty());
}

#[test]
fn review_comment_body_updates_are_scoped_and_keep_current_metadata() {
    let mut state = AppState::new();
    let original = ReviewComment::file("a.rs", 2, "Original");
    state.add_review_comment("chat-1", original.clone());
    state.add_review_comment("chat-2", original.clone());
    state.begin_review_comment_flush("chat-1", 1);
    state.update_review_comment_line("chat-1", &original.id, 9);
    state.rename_review_comment_path("chat-1", "a.rs", "renamed.rs");
    state.update_review_comment_body("chat-1", &original.id, "Revised".into());
    let mut expected = original.clone();
    expected.path = "renamed.rs".into();
    expected.line = 9;
    expected.body = "Revised".into();
    assert_eq!(state.review_comments("chat-1"), &[expected]);
    assert_eq!(
        state.review_comments("chat-2"),
        std::slice::from_ref(&original)
    );
    assert!(state.review_comment_flush_pending("chat-1"));
    state.remove_review_comment("chat-1", &original.id);
    state.update_review_comment_body("chat-1", &original.id, "Stale".into());
    state.update_review_comment_body("missing-chat", &original.id, "Stale".into());
    assert!(state.review_comments("chat-1").is_empty());
    assert!(state.review_comments("missing-chat").is_empty());
}

#[test]
fn review_comment_flush_waits_for_every_file_surface() {
    let mut state = AppState::new();

    state.begin_review_comment_flush("chat-1", 1);
    state.begin_review_comment_flush("chat-1", 2);
    assert!(state.review_comment_flush_pending("chat-1"));

    state.finish_review_comment_flush("chat-1", 1);
    assert!(state.review_comment_flush_pending("chat-1"));

    state.finish_review_comment_flush("chat-1", 2);
    assert!(!state.review_comment_flush_pending("chat-1"));
}

#[test]
fn version_triple_parses_and_gates_device_features() {
    assert_eq!(version_triple("0.2.12"), Some((0, 2, 12)));
    assert_eq!(version_triple("0.2.12-beta.1"), Some((0, 2, 12)));
    assert_eq!(version_triple("1.0.0+build7"), Some((1, 0, 0)));
    assert_eq!(version_triple("0.2"), None);
    assert_eq!(version_triple("garbage"), None);

    let mut s = AppState::default();
    assert!(
        !s.device_version_at_least("d1", (0, 2, 12)),
        "unknown device conservatively fails the gate"
    );
    s.devices = vec![Device {
        id: "d1".into(),
        name: "laptop".into(),
        platform: "macos".into(),
        last_seen_at: None,
        created_at: None,
        version: Some("0.2.12".into()),
        cursor_sdk_version: None,
        capabilities: Vec::new(),
    }];
    assert!(s.device_version_at_least("d1", (0, 2, 12)));
    assert!(!s.device_version_at_least("d1", (0, 2, 13)));
    s.devices[0].version = None;
    assert!(
        !s.device_version_at_least("d1", (0, 2, 12)),
        "unstamped version conservatively fails the gate"
    );
}

#[test]
#[allow(clippy::field_reassign_with_default)] // field set after default; kept as written
fn explicit_capabilities_distinguish_same_version_builds() {
    let mut state = AppState::default();
    state.devices = vec![
        Device {
            id: "personal".into(),
            name: "personal".into(),
            platform: "macos".into(),
            last_seen_at: None,
            created_at: None,
            version: Some("0.2.31".into()),
            cursor_sdk_version: None,
            capabilities: vec![mast_proto::capabilities::MESSAGE_QUEUE_V1.into()],
        },
        Device {
            id: "upstream".into(),
            name: "upstream".into(),
            platform: "macos".into(),
            last_seen_at: None,
            created_at: None,
            version: Some("0.2.31".into()),
            cursor_sdk_version: None,
            capabilities: Vec::new(),
        },
    ];

    assert!(state.device_supports("personal", mast_proto::capabilities::MESSAGE_QUEUE_V1));
    assert!(!state.device_supports("upstream", mast_proto::capabilities::MESSAGE_QUEUE_V1));
}

#[test]
fn delivery_degradation_and_queued_sends_tell_the_truth() {
    use mast_proto::{ChatConnectivity, ConnectivityState};
    let now = Utc::now();
    let mut s = AppState {
        local_device_id: Some("local".into()),
        ..Default::default()
    };
    let mut remote = chat("c-remote", 0, None);
    remote.device_id = "remote".into();
    let mut local = chat("c-local", 0, None);
    local.device_id = "local".into();
    s.chats = vec![remote, local];
    s.devices = vec![Device {
        id: "remote".into(),
        name: "vps".into(),
        platform: "linux".into(),
        last_seen_at: Some(now),
        created_at: None,
        version: None,
        cursor_sdk_version: None,
        capabilities: Vec::new(),
    }];
    s.connectivity.state = ConnectivityState::Connected;
    s.connectivity.chats = vec![ChatConnectivity {
        chat_id: "c-remote".into(),
        connected: true,
        pending_pushes: 0,
    }];

    // Healthy: nothing degraded.
    assert!(!s.chat_delivery_degraded("c-remote"));
    assert!(!s.chat_delivery_degraded("c-local"));

    // The chat's own room down → degraded even while globally Connected.
    s.connectivity.chats[0].connected = false;
    assert!(s.chat_delivery_degraded("c-remote"));
    s.connectivity.chats[0].connected = true;

    // Host gone presence-dark → degraded (a send would queue at best).
    s.devices[0].last_seen_at = Some(now - TimeDelta::minutes(10));
    assert!(s.chat_delivery_degraded("c-remote"));
    s.devices[0].last_seen_at = Some(now);

    // OS offline: remote degrades; a locally-hosted chat NEVER does (the
    // queued command executes on this device even fully offline).
    s.connectivity.state = ConnectivityState::Offline;
    assert!(s.chat_delivery_degraded("c-remote"));
    assert!(!s.chat_delivery_degraded("c-local"));

    // Local profile (Disabled): nothing degrades.
    s.connectivity.state = ConnectivityState::Disabled;
    assert!(!s.chat_delivery_degraded("c-remote"));

    // Queued = pending send + degraded path — and degradation HOLDS the
    // overlay past the grace window instead of silently expiring (the
    // no-trace hole).
    s.connectivity.state = ConnectivityState::Offline;
    s.begin_pending_send("c-remote", "m1", now - TimeDelta::seconds(200));
    assert!(s.send_pending("c-remote", now));
    assert!(s.send_queued("c-remote", now));
    // Past the grace: the explicit failed state surfaces alongside.
    assert!(s.send_undelivered("c-remote", now));
    // Retry restarts the clock: back to Queued, no longer failed.
    s.retry_pending_send("c-remote", now);
    assert!(!s.send_undelivered("c-remote", now));
    assert!(s.send_queued("c-remote", now));
    // Path healed with a stale unacked send: the overlay expires after
    // the grace rather than holding forever.
    s.retry_pending_send("c-remote", now - TimeDelta::seconds(200));
    s.connectivity.state = ConnectivityState::Connected;
    assert!(!s.send_pending("c-remote", now));
    assert!(!s.send_queued("c-remote", now));
    // …but the explicit undelivered flag still tells the truth.
    assert!(s.send_undelivered("c-remote", now));
}
