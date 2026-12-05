//! The engine client: a thin, reconnecting wrapper over `mast_rpc` with the
//! snapshot/resolve helpers the tools share.
//!
//! Watch streams are the engine's only read surface for chats, devices,
//! spaces, sessions, and transcripts — there is no one-shot "get" RPC. A
//! snapshot here is "subscribe, take the first item, drop" (drop cancels
//! server-side), which is exactly what the sidebar does on attach.

use std::sync::Arc;
use std::time::{Duration, Instant};

use anyhow::{Context, anyhow, bail};
use mast_doc::{
    SessionCommandPayload, SessionMessageEntry, TranscriptFrame, apply_transcript_frame,
};
use mast_proto::agent_tools::{self, AgentOrigin};
use mast_proto::{
    Chat, Device, HarnessId, Model, ReasoningLevel, Session, SessionStatus, Space, SteeringMode,
};
use mast_rpc::{RpcClient, RpcError, connect_ws_bearer, connect_ws_peer, methods};

/// Tag a paired-device dial from this server carries so the peer serves it its read allowlist only; a local engine ignores it.
const PEER_CLIENT_TAG: &str = "mcp";
use serde::Deserialize;
use serde_json::{Value, json};
use tokio::sync::{Mutex, mpsc};

/// First-item wait for a watch snapshot. Localhost; the engine answers
/// watch attaches in milliseconds unless it is still assembling stores.
const SNAPSHOT_TIMEOUT: Duration = Duration::from_secs(15);
/// Gap between resubscribes when a watch stream ends at a lifecycle
/// boundary (chat2 cutover etc.) — the same contract the UI follows.
const RESUBSCRIBE_DELAY: Duration = Duration::from_millis(300);

/// The per-Run capability token the engine injected (`MAST_AGENT_TOKEN`),
/// if any. A self-declared origin (the old `MAST_CHAT_ID`) is never read:
/// who this server speaks for is whatever the engine says the token is.
pub fn token_from_env() -> Option<String> {
    mast_proto::env::var(agent_tools::TOKEN_ENV)
        .ok()
        .map(|v| v.trim().to_owned())
        .filter(|v| !v.is_empty())
}

/// `ListHarnesses` row — the engine's `HarnessDescriptor`, re-declared here
/// so this crate does not link the engine.
#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct HarnessInfo {
    pub id: HarnessId,
    pub name: String,
    #[serde(default)]
    pub supports_steering: bool,
    #[serde(default = "default_steering_mode")]
    pub steering_mode: SteeringMode,
    #[serde(default)]
    pub reasoning_levels: Vec<ReasoningLevel>,
    #[serde(default = "default_true")]
    pub installed: bool,
    #[serde(default)]
    pub enabled: Option<bool>,
}

fn default_true() -> bool {
    true
}

fn default_steering_mode() -> SteeringMode {
    SteeringMode::TurnBoundary
}

impl HarnessInfo {
    /// Offered on this device: installed and not switched off in Settings.
    pub fn available(&self) -> bool {
        self.installed && self.enabled.unwrap_or(true)
    }

    /// Can take a prompt inside the running turn (the composer's "Steer").
    pub fn steers_mid_turn(&self) -> bool {
        self.supports_steering && self.steering_mode == SteeringMode::StepBoundary
    }
}

/// Why a `wait_for_turn` returned.
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize)]
#[serde(rename_all = "camelCase")]
pub enum TurnOutcome {
    /// The chat finished a turn (or was already idle with nothing pending).
    Completed,
    /// The agent asked a question and is blocked on `respond_to_input`.
    AwaitingInput,
    /// The run failed.
    Errored,
    /// The deadline passed with the chat still working (or never starting).
    TimedOut,
}

/// The calls a paired-device server makes against its peer on an agent's
/// behalf: the writes above plus the bundle calls of `peer_push_branch` and
/// `peer_fetch_branch`.
/// Each is admitted at the local engine just before it is sent, so a push
/// stops at its next chunk once the chat is handed off.
const PEER_WRITES: [&str; 7] = [
    methods::MUTATE,
    methods::QUEUE_COMMAND,
    methods::QUEUE_MESSAGE,
    methods::REPORT_TO_PARENT,
    mast_proto::peer_link::PEER_GIT_PUT,
    mast_proto::peer_link::PEER_GIT_APPLY,
    // Starts a fetch, whose branch is then written to a local repo.
    mast_proto::peer_link::PEER_GIT_BUNDLE,
];

/// The engine calls an agent's native tools write through. With a Run token
/// they go through the engine's `agent_rpc` (admitted, counted, and refused
/// once the chat was handed off) instead of as plain calls.
const AGENT_WRITES: [&str; 4] = [
    methods::MUTATE,
    methods::QUEUE_COMMAND,
    methods::QUEUE_MESSAGE,
    methods::REPORT_TO_PARENT,
];

pub struct Mast {
    url: String,
    token: Option<String>,
    /// For a paired-device server: the local engine's address and the Run
    /// token, used only to admit a mutation there before it starts.
    admission: Option<(String, String)>,
    /// Bearer for a paired peer's listener; `None` for the local engine.
    bearer: Option<String>,
    rpc: Mutex<Option<Arc<RpcClient>>>,
    /// A view of a paired device that runs through the local engine: every call
    /// goes out as that engine's `peer_call` with the Run token, so a handed-off
    /// chat is refused there and a write is recorded until the peer answers.
    via: Option<PeerVia>,
}

struct PeerVia {
    peer: String,
    local: Arc<Mast>,
}

/// The peer's capability probe before a bundle is sent; the engine's `peer_call`
/// sends it as it is (it has no effect to settle).
const PEER_PREFLIGHT: &str = "PeerPreflight";

/// How often a watch opened through a peer view asks the peer again.
const VIA_POLL: Duration = Duration::from_secs(2);

impl Mast {
    /// Lazy dialer: nothing connects until the first tool call, so `zeron
    /// mcp` starts (and answers `initialize`) even before the engine is up.
    pub fn new(url: String, token: Option<String>) -> Self {
        Self {
            url,
            token,
            admission: None,
            bearer: None,
            rpc: Mutex::new(None),
            via: None,
        }
    }

    /// Lazy dialer for a paired peer's engine: no Run token (the peer treats
    /// this as the unscoped human-style MCP server), a bearer for its handshake.
    pub fn new_peer(url: String, bearer: String) -> Self {
        Self {
            url,
            token: None,
            admission: None,
            bearer: Some(bearer),
            rpc: Mutex::new(None),
            via: None,
        }
    }

    /// The paired device `peer`, reached through this server's own engine: its
    /// reads and writes go out as `peer_call`, authenticated by the Run token
    /// this server holds, which never leaves it.
    pub fn peer_view(local: Arc<Mast>, peer: &str) -> anyhow::Result<Mast> {
        if !local.has_token() || local.is_peer() {
            bail!("`peer` is available to agents Mast started in a project's chat, through the mast-agent server");
        }
        Ok(Self {
            url: String::new(),
            token: None,
            admission: None,
            bearer: None,
            rpc: Mutex::new(None),
            via: Some(PeerVia { peer: peer.to_owned(), local }),
        })
    }

    /// Let a paired-device server admit its mutations at the local engine
    /// (`local_url`, with the Run `token`) before it starts them.
    pub fn with_admission(mut self, local_url: String, token: String) -> Self {
        self.admission = Some((local_url, token));
        self
    }

    /// Ask the local engine to admit a mutation this paired-device server is
    /// about to run for the agent: a chat that was handed off is refused, and
    /// the call stays counted until [`Self::release`]. `None` without admission.
    pub async fn admit(&self, tool: &str) -> anyhow::Result<Option<String>> {
        let Some((url, token)) = &self.admission else {
            return Ok(None);
        };
        let client = connect_ws_bearer(url, None)
            .await
            .map_err(|e| anyhow!("no Mast engine listening at {url} ({e}) — is Mast running?"))?;
        let reply = client
            .call(
                agent_tools::TOOL_CALL_METHOD,
                json!({ "token": token, "tool": agent_tools::tools::CALL_ADMIT, "arguments": { "tool": tool } }),
            )
            .await
            .map_err(|e| anyhow!("{e}"))?;
        Ok(reply.get("lease").and_then(Value::as_str).map(str::to_owned))
    }

    /// End an admission; best effort (the engine drops one that is never
    /// released after two minutes).
    pub async fn release(&self, lease: &str) {
        let Some((url, token)) = &self.admission else {
            return;
        };
        if let Ok(client) = connect_ws_bearer(url, None).await {
            let _ = client
                .call(
                    agent_tools::TOOL_CALL_METHOD,
                    json!({ "token": token, "tool": agent_tools::tools::CALL_RELEASE, "arguments": { "lease": lease } }),
                )
                .await;
        }
    }

    /// Wrap an already-connected client (tests, in-process embedding).
    pub fn with_client(client: RpcClient, token: Option<String>) -> Self {
        Self {
            url: String::new(),
            token,
            admission: None,
            bearer: None,
            rpc: Mutex::new(Some(Arc::new(client))),
            via: None,
        }
    }

    #[cfg(test)]
    pub(crate) fn with_peer_client(client: RpcClient) -> Self {
        let mut mast = Self::with_client(client, None);
        mast.bearer = Some("test-pairing".into());
        mast
    }

    /// Whether this server proxies a paired device's engine (`MAST_PEER_URL`).
    pub fn is_peer(&self) -> bool {
        self.bearer.is_some() || self.via.is_some()
    }

    /// Whether this server is a direct registration of a paired device: it
    /// reads there and writes nothing.
    pub fn is_direct_peer(&self) -> bool {
        self.bearer.is_some()
    }

    /// Whether the engine injected this server into an agent Run.
    pub fn has_token(&self) -> bool {
        self.token.is_some()
    }

    /// Who this server speaks for, re-authenticated with the engine on every
    /// call: `None` without a token (a human running `zeron mcp` from a
    /// terminal), the token's Chat when the engine accepts it, an error when
    /// it does not (revoked when its Run ended, or forged).
    pub async fn authenticate(&self) -> anyhow::Result<Option<AgentOrigin>> {
        let Some(token) = self.token.as_deref() else {
            return Ok(None);
        };
        let value = self
            .call(agent_tools::AUTHENTICATE_METHOD, json!({ "token": token }))
            .await
            .map_err(|e| anyhow!("Mast refused this agent's token: {e}"))?;
        let origin =
            serde_json::from_value(value).context("AgentAuthenticate: unexpected shape")?;
        Ok(Some(origin))
    }

    /// One token-authenticated agent tool call (the engine derives the
    /// originating Chat from the token).
    pub async fn agent_tool(&self, tool: &str, arguments: Value) -> anyhow::Result<Value> {
        let token = self.token.as_deref().ok_or_else(|| {
            anyhow!("{tool} is only available to agents Mast started in a project's chat")
        })?;
        // Boxed: `call` routes agent writes back through here.
        Box::pin(self.call(
            agent_tools::TOOL_CALL_METHOD,
            json!({ "token": token, "tool": tool, "arguments": arguments }),
        ))
        .await
    }

    async fn client(&self) -> anyhow::Result<Arc<RpcClient>> {
        let mut slot = self.rpc.lock().await;
        if let Some(client) = slot.as_ref() {
            return Ok(client.clone());
        }
        if self.url.is_empty() {
            bail!("engine connection closed");
        }
        let client = connect_ws_peer(&self.url, self.bearer.as_deref(), Some(PEER_CLIENT_TAG)).await.map_err(|e| {
            if self.bearer.is_some() && e.to_string().contains("401 Unauthorized") {
                anyhow!(
                    "the peer at {} rejected this token (revoked, expired, or never paired); run `mast peer add` again",
                    self.url
                )
            } else {
                anyhow!(
                    "no Mast engine listening at {} ({e}) — is Mast running?",
                    self.url
                )
            }
        })?;
        let client = Arc::new(client);
        *slot = Some(client.clone());
        Ok(client)
    }

    async fn forget_client(&self) {
        self.rpc.lock().await.take();
    }

    /// Unary call with one reconnect on a closed socket (the engine
    /// restarted underneath a long-lived agent session).
    pub async fn call(&self, method: &str, params: Value) -> anyhow::Result<Value> {
        if let Some(via) = &self.via {
            return Self::call_via(via, method, params).await;
        }
        // A write made for an agent runs inside the engine's counted, hand-off
        // checked `agent_rpc`, so a predecessor's late write is refused and an
        // admitted one is finished before its successor starts.
        if self.token.is_some() && !self.is_peer() && AGENT_WRITES.contains(&method) {
            return self
                .agent_tool(agent_tools::tools::AGENT_RPC, json!({ "method": method, "params": params }))
                .await;
        }
        // A paired-device server admits each write at the local engine just before
        // it sends it and releases it after the reply: the call is counted for
        // exactly as long as the write runs, never through a wait.
        if self.is_peer() && self.admission.is_some() && PEER_WRITES.contains(&method) {
            let lease = self.admit(method).await?;
            let result = self.call_direct(method, params).await;
            if let Some(lease) = lease {
                self.release(&lease).await;
            }
            return result;
        }
        self.call_direct(method, params).await
    }

    /// One call to the paired device, sent by the local engine as `peer_call`.
    /// The peer's writes are recorded there until the peer has answered for
    /// them; everything else is a read.
    async fn call_via(via: &PeerVia, method: &str, params: Value) -> anyhow::Result<Value> {
        let snapshot = !PEER_WRITES.contains(&method) && method != PEER_PREFLIGHT;
        Box::pin(via.local.agent_tool(
            agent_tools::tools::PEER_CALL,
            json!({ "peer": via.peer, "method": method, "params": params, "snapshot": snapshot }),
        ))
        .await
    }

    async fn call_direct(&self, method: &str, params: Value) -> anyhow::Result<Value> {
        let client = self.client().await?;
        match client.call(method, params.clone()).await {
            Err(RpcError::Closed) => {
                self.forget_client().await;
                let client = self.client().await?;
                client
                    .call(method, params)
                    .await
                    .map_err(|e| anyhow!("{method}: {e}"))
            }
            other => other.map_err(|e| anyhow!("{method}: {e}")),
        }
    }

    /// Open a watch stream (reconnecting once if the socket is gone).
    pub async fn subscribe(
        &self,
        method: &str,
        params: Value,
    ) -> anyhow::Result<mpsc::Receiver<Value>> {
        if let Some(via) = &self.via {
            return Self::poll_via(via, method, params).await;
        }
        let client = self.client().await?;
        match client.subscribe(method, params.clone()).await {
            Err(RpcError::Closed) => {
                self.forget_client().await;
                let client = self.client().await?;
                client
                    .subscribe(method, params)
                    .await
                    .map_err(|e| anyhow!("{method}: {e}"))
            }
            other => other.map_err(|e| anyhow!("{method}: {e}")),
        }
    }

    /// A watch through a peer view: the engine can only return a watch's first
    /// frame, so each item here is a fresh snapshot, asked again every
    /// [`VIA_POLL`] until the receiver is dropped.
    async fn poll_via(via: &PeerVia, method: &str, params: Value) -> anyhow::Result<mpsc::Receiver<Value>> {
        let first = Self::call_via(via, method, params.clone()).await?;
        let (tx, rx) = mpsc::channel(1);
        let (peer, local, method) = (via.peer.clone(), via.local.clone(), method.to_owned());
        tokio::spawn(async move {
            let via = PeerVia { peer, local };
            if tx.send(first).await.is_err() {
                return;
            }
            loop {
                tokio::select! {
                    _ = tx.closed() => return,
                    _ = tokio::time::sleep(VIA_POLL) => {}
                }
                match Self::call_via(&via, &method, params.clone()).await {
                    Ok(item) => {
                        if tx.send(item).await.is_err() {
                            return;
                        }
                    }
                    // The watch ends; the caller resubscribes or times out.
                    Err(_) => return,
                }
            }
        });
        Ok(rx)
    }

    /// First item of a watch stream, then cancel it.
    pub async fn snapshot(&self, method: &str, params: Value) -> anyhow::Result<Value> {
        if let Some(via) = &self.via {
            return Self::call_via(via, method, params).await;
        }
        let mut rx = self.subscribe(method, params).await?;
        match tokio::time::timeout(SNAPSHOT_TIMEOUT, rx.recv()).await {
            Ok(Some(item)) => Ok(item),
            Ok(None) => bail!("{method}: stream ended before its first snapshot"),
            Err(_) => bail!(
                "{method}: no snapshot within {}s",
                SNAPSHOT_TIMEOUT.as_secs()
            ),
        }
    }

    async fn snapshot_as<T: serde::de::DeserializeOwned>(
        &self,
        method: &str,
        params: Value,
    ) -> anyhow::Result<T> {
        let value = self.snapshot(method, params).await?;
        serde_json::from_value(value).with_context(|| format!("{method}: unexpected shape"))
    }

    // ---- reads -------------------------------------------------------------

    pub async fn local_device_id(&self) -> anyhow::Result<String> {
        let value = self.call(methods::LOCAL_DEVICE, json!({})).await?;
        value
            .get("deviceId")
            .and_then(Value::as_str)
            .map(str::to_owned)
            .ok_or_else(|| anyhow!("LocalDevice reply missing deviceId"))
    }

    pub async fn engine_info(&self) -> anyhow::Result<Value> {
        self.call(methods::ENGINE_INFO, json!({})).await
    }

    pub async fn devices(&self) -> anyhow::Result<Vec<Device>> {
        self.snapshot_as(methods::WATCH_DEVICES, json!({})).await
    }

    pub async fn spaces(&self) -> anyhow::Result<Vec<Space>> {
        self.snapshot_as(methods::WATCH_SPACES, json!({})).await
    }

    /// Every chat. `once` ends the engine's stream after the first frame, so
    /// it does not serialize another full list on the next change.
    pub async fn chats(&self) -> anyhow::Result<Vec<Chat>> {
        self.snapshot_as(methods::WATCH_CHATS, json!({ "once": true })).await
    }

    /// The chats among `ids` (an engine that predates the filter sends every
    /// chat, so callers must still match on id).
    pub async fn chats_by_ids(&self, ids: &[&str]) -> anyhow::Result<Vec<Chat>> {
        self.snapshot_as(methods::WATCH_CHATS, json!({ "ids": ids, "once": true }))
            .await
    }

    pub async fn sessions(&self) -> anyhow::Result<Vec<Session>> {
        self.snapshot_as(methods::WATCH_SESSIONS, json!({ "once": true })).await
    }

    pub async fn harnesses(&self) -> anyhow::Result<Vec<HarnessInfo>> {
        let value = self.call(methods::LIST_HARNESSES, json!({})).await?;
        serde_json::from_value(value).context("ListHarnesses: unexpected shape")
    }

    pub async fn models(&self, harness: HarnessId) -> anyhow::Result<Vec<Model>> {
        let value = self
            .call(methods::LIST_MODELS, json!({ "harness": harness }))
            .await?;
        serde_json::from_value(value).context("ListModels: unexpected shape")
    }

    /// The full transcript: attach, take the opening `reset` frame, detach.
    pub async fn transcript(&self, chat_id: &str) -> anyhow::Result<Vec<SessionMessageEntry>> {
        let mut rx = self
            .subscribe(methods::WATCH_DOC_MESSAGES, json!({ "chatId": chat_id }))
            .await?;
        let mut entries = Vec::new();
        let deadline = Instant::now() + SNAPSHOT_TIMEOUT;
        loop {
            let remaining = deadline.saturating_duration_since(Instant::now());
            if remaining.is_zero() {
                bail!(
                    "WatchDocMessages: no transcript within {}s",
                    SNAPSHOT_TIMEOUT.as_secs()
                );
            }
            let item = match tokio::time::timeout(remaining, rx.recv()).await {
                Ok(Some(item)) => item,
                Ok(None) => bail!("WatchDocMessages: stream ended before the transcript arrived"),
                Err(_) => bail!(
                    "WatchDocMessages: no transcript within {}s",
                    SNAPSHOT_TIMEOUT.as_secs()
                ),
            };
            let is_reset = item.get("reset").is_some();
            let frame: TranscriptFrame =
                serde_json::from_value(item).context("WatchDocMessages: bad frame")?;
            apply_transcript_frame(&mut entries, frame).map_err(|e| anyhow!("transcript: {e}"))?;
            if is_reset {
                return Ok(entries);
            }
        }
    }

    // ---- writes ------------------------------------------------------------

    pub async fn mutate(&self, params: Value) -> anyhow::Result<Value> {
        self.call(methods::MUTATE, params).await
    }

    /// Durable command into the chat doc; the host device drains it.
    pub async fn queue_command(
        &self,
        chat_id: &str,
        payload: &SessionCommandPayload,
    ) -> anyhow::Result<String> {
        self.queue_command_from(chat_id, payload, None).await
    }

    /// [`Self::queue_command`] for a message an agent chat sent: `source` is
    /// that chat, so the host can deliver its earlier queued notes first.
    pub async fn queue_command_from(
        &self,
        chat_id: &str,
        payload: &SessionCommandPayload,
        source: Option<&str>,
    ) -> anyhow::Result<String> {
        let command = serde_json::to_value(payload).context("serialize command")?;
        let mut params = json!({ "chatId": chat_id, "command": command });
        if let Some(source) = source {
            params["sourceChatId"] = json!(source);
        }
        let reply = self.call(methods::QUEUE_COMMAND, params).await?;
        Ok(reply
            .get("commandId")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_owned())
    }

    /// Queue-row send for a busy chat whose harness cannot steer mid-turn:
    /// the host promotes it when the live turn ends.
    pub async fn queue_message(&self, chat_id: &str, text: &str) -> anyhow::Result<String> {
        self.queue_message_from(chat_id, text, None).await
    }

    /// [`Self::queue_message`] for a note an agent chat sent: `source` is
    /// stamped on the queued row.
    pub async fn queue_message_from(
        &self,
        chat_id: &str,
        text: &str,
        source: Option<&str>,
    ) -> anyhow::Result<String> {
        let mut params = json!({ "chatId": chat_id, "text": text, "holdForTurnEnd": true });
        if let Some(source) = source {
            params["sourceChatId"] = json!(source);
        }
        let reply = self.call(methods::QUEUE_MESSAGE, params).await?;
        Ok(reply
            .get("id")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_owned())
    }

    // ---- resolution --------------------------------------------------------

    /// Full id, unique id prefix, or exact (case-insensitive) title.
    pub async fn resolve_chat(&self, key: &str) -> anyhow::Result<Chat> {
        let key = key.trim();
        if key.is_empty() {
            bail!("chat is required");
        }
        // An exact id is the first rule, so the one row settles it.
        if let Ok(rows) = self.chats_by_ids(&[key]).await
            && let Some(chat) = rows.into_iter().find(|c| c.id == key)
        {
            return Ok(chat);
        }
        let chats = self.chats().await?;
        resolve_chat_in(&chats, key)
    }

    /// Space id, exact path, display name, or unique path suffix.
    pub async fn resolve_space(&self, key: &str) -> anyhow::Result<Space> {
        let spaces = self.spaces().await?;
        resolve_space_in(&spaces, key.trim())
    }

    /// Device id or exact name; `None` means this engine's own device.
    pub async fn resolve_device_id(&self, key: Option<&str>) -> anyhow::Result<String> {
        let Some(key) = key.map(str::trim).filter(|k| !k.is_empty()) else {
            return self.local_device_id().await;
        };
        let devices = self.devices().await?;
        if let Some(device) = devices.iter().find(|d| d.id == key) {
            return Ok(device.id.clone());
        }
        let by_name: Vec<&Device> = devices
            .iter()
            .filter(|d| d.name.eq_ignore_ascii_case(key))
            .collect();
        match by_name.as_slice() {
            [one] => Ok(one.id.clone()),
            [] => bail!(
                "no device matches {key:?}; known: {}",
                devices
                    .iter()
                    .map(|d| format!("{} ({})", d.name, d.id))
                    .collect::<Vec<_>>()
                    .join(", ")
            ),
            many => bail!(
                "{} devices are named {key:?}; use an id: {}",
                many.len(),
                many.iter()
                    .map(|d| d.id.as_str())
                    .collect::<Vec<_>>()
                    .join(", ")
            ),
        }
    }

    // ---- turn waiting ------------------------------------------------------

    /// Block until `chat`'s turn settles.
    ///
    /// `expect_turn` says a send is in flight: the wait then ends only when
    /// the session row moves past `baseline` (a new `last_completed_turn`,
    /// an `awaitingInput`/`errored` stamp newer than the baseline, or a
    /// working→idle edge) — a chat with no row yet, or an idle row identical
    /// to the baseline, is a run that has not started and keeps waiting.
    /// Without `expect_turn` the current posture is answered immediately
    /// unless the chat is working.
    pub async fn wait_for_turn(
        &self,
        chat: &Chat,
        baseline: Option<&Session>,
        expect_turn: bool,
        timeout: Duration,
    ) -> anyhow::Result<(TurnOutcome, Option<Session>)> {
        let deadline = Instant::now() + timeout;
        let mut saw_working = false;
        let mut last: Option<Session> = baseline.cloned();
        'resubscribe: loop {
            if deadline.saturating_duration_since(Instant::now()).is_zero() {
                return Ok((TurnOutcome::TimedOut, last));
            }
            let mut rx = self.subscribe(methods::WATCH_SESSIONS, json!({})).await?;
            loop {
                let remaining = deadline.saturating_duration_since(Instant::now());
                if remaining.is_zero() {
                    return Ok((TurnOutcome::TimedOut, last));
                }
                let item = match tokio::time::timeout(remaining, rx.recv()).await {
                    Ok(Some(item)) => item,
                    Ok(None) => {
                        tokio::time::sleep(RESUBSCRIBE_DELAY).await;
                        continue 'resubscribe;
                    }
                    Err(_) => return Ok((TurnOutcome::TimedOut, last)),
                };
                let sessions: Vec<Session> = match serde_json::from_value(item) {
                    Ok(sessions) => sessions,
                    Err(err) => {
                        tracing::warn!(error = %err, "WatchSessions: unexpected item");
                        continue;
                    }
                };
                let Some(session) = session_for(&sessions, chat) else {
                    // No row at all: the chat never ran. With a send in
                    // flight the row appears when the host picks it up.
                    if expect_turn {
                        continue;
                    }
                    return Ok((TurnOutcome::Completed, None));
                };
                let advanced = baseline.is_none_or(|b| {
                    session.updated_at > b.updated_at
                        || session.last_completed_turn != b.last_completed_turn
                });
                match session.status {
                    SessionStatus::Working => {
                        saw_working = true;
                        last = Some(session);
                    }
                    SessionStatus::AwaitingInput if advanced || saw_working => {
                        return Ok((TurnOutcome::AwaitingInput, Some(session)));
                    }
                    SessionStatus::Errored if advanced || saw_working => {
                        return Ok((TurnOutcome::Errored, Some(session)));
                    }
                    SessionStatus::Idle => {
                        let turn_changed = match baseline {
                            Some(b) => b.last_completed_turn != session.last_completed_turn,
                            // A row that did not exist at send time only
                            // counts once it records a finished turn.
                            None if expect_turn => session.last_completed_turn.is_some(),
                            None => true,
                        };
                        if turn_changed || saw_working {
                            return Ok((TurnOutcome::Completed, Some(session)));
                        }
                        last = Some(session);
                    }
                    _ => {
                        last = Some(session);
                    }
                }
            }
        }
    }
}

/// The session row that speaks for `chat`: the host device's, else the
/// freshest one (a chat re-homed mid-flight can briefly have two).
pub fn session_for(sessions: &[Session], chat: &Chat) -> Option<Session> {
    let mine: Vec<&Session> = sessions.iter().filter(|s| s.chat_id == chat.id).collect();
    mine.iter()
        .find(|s| s.device_id == chat.device_id)
        .or_else(|| mine.iter().max_by_key(|s| s.updated_at))
        .map(|s| (*s).clone())
}

pub fn resolve_chat_in(chats: &[Chat], key: &str) -> anyhow::Result<Chat> {
    if let Some(chat) = chats.iter().find(|c| c.id == key) {
        return Ok(chat.clone());
    }
    let by_prefix: Vec<&Chat> = chats.iter().filter(|c| c.id.starts_with(key)).collect();
    if let [one] = by_prefix.as_slice() {
        return Ok((*one).clone());
    }
    let by_title: Vec<&Chat> = chats
        .iter()
        .filter(|c| {
            c.title
                .as_deref()
                .is_some_and(|t| t.trim().eq_ignore_ascii_case(key))
        })
        .collect();
    if let [one] = by_title.as_slice() {
        return Ok((*one).clone());
    }
    if by_prefix.len() > 1 {
        bail!(
            "{} chats start with {key:?}; be more specific: {}",
            by_prefix.len(),
            by_prefix
                .iter()
                .map(|c| short(&c.id))
                .collect::<Vec<_>>()
                .join(", ")
        );
    }
    if by_title.len() > 1 {
        bail!(
            "{} chats are titled {key:?}; use an id: {}",
            by_title.len(),
            by_title
                .iter()
                .map(|c| short(&c.id))
                .collect::<Vec<_>>()
                .join(", ")
        );
    }
    bail!("no chat matches {key:?} (id, id prefix, or exact title); try list_chats")
}

pub fn resolve_space_in(spaces: &[Space], key: &str) -> anyhow::Result<Space> {
    if key.is_empty() {
        bail!("project is required");
    }
    if let Some(space) = spaces.iter().find(|s| s.id == key || s.path == key) {
        return Ok(space.clone());
    }
    let normalized = key.trim_end_matches(['/', '\\']);
    let by_name: Vec<&Space> = spaces
        .iter()
        .filter(|s| s.display_name().eq_ignore_ascii_case(normalized))
        .collect();
    if let [one] = by_name.as_slice() {
        return Ok((*one).clone());
    }
    let by_suffix: Vec<&Space> = spaces
        .iter()
        .filter(|s| {
            let path = s.path.trim_end_matches(['/', '\\']);
            path.ends_with(normalized) || path.contains(normalized)
        })
        .collect();
    if let [one] = by_suffix.as_slice() {
        return Ok((*one).clone());
    }
    let candidates = if by_name.len() > 1 {
        &by_name
    } else {
        &by_suffix
    };
    if candidates.len() > 1 {
        bail!(
            "{} projects match {key:?}; use an id: {}",
            candidates.len(),
            candidates
                .iter()
                .map(|s| format!("{} ({})", s.path, s.id))
                .collect::<Vec<_>>()
                .join(", ")
        );
    }
    bail!("no project matches {key:?} (id, path, or name); try list_projects")
}

/// Eight-char id prefix, the sidebar's convention.
pub fn short(id: &str) -> &str {
    &id[..id.len().min(8)]
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::Utc;

    /// Every method this server sends a paired device must be a write it hides
    /// behind the `peer` argument or a read the peer's allowlist serves.
    #[test]
    fn every_peer_read_the_mcp_server_makes_is_on_the_peer_read_allowlist() {
        let writes: Vec<&str> = PEER_WRITES.iter().chain(AGENT_WRITES.iter()).copied().collect();
        let mut sent = Vec::new();
        for source in [include_str!("mast.rs"), include_str!("peer_git.rs"), include_str!("tools.rs")] {
            let source = source.split("#[cfg(test)]").next().unwrap();
            for token in source.split(|c: char| !(c.is_ascii_alphanumeric() || c == '_' || c == ':')) {
                let is_method = token.starts_with("methods::");
                let is_git_call = token.starts_with("wire::PEER_GIT_") && !token.contains("BYTES");
                if is_method || is_git_call {
                    sent.push(token.to_string());
                }
            }
        }
        assert!(sent.len() > 10, "the scan found the call sites");
        for token in sent {
            let value = match token.as_str() {
                "methods::LOCAL_DEVICE" => methods::LOCAL_DEVICE,
                "methods::ENGINE_INFO" => methods::ENGINE_INFO,
                "methods::WATCH_DEVICES" => methods::WATCH_DEVICES,
                "methods::WATCH_SPACES" => methods::WATCH_SPACES,
                "methods::WATCH_CHATS" => methods::WATCH_CHATS,
                "methods::WATCH_SESSIONS" => methods::WATCH_SESSIONS,
                "methods::WATCH_DOC_MESSAGES" => methods::WATCH_DOC_MESSAGES,
                "methods::WATCH_WORK_OUTLINE" => methods::WATCH_WORK_OUTLINE,
                "methods::LIST_HARNESSES" => methods::LIST_HARNESSES,
                "methods::LIST_MODELS" => methods::LIST_MODELS,
                "wire::PEER_GIT_READ" => mast_proto::peer_link::PEER_GIT_READ,
                "wire::PEER_GIT_BUNDLE" => mast_proto::peer_link::PEER_GIT_BUNDLE,
                "methods::MUTATE" | "methods::QUEUE_COMMAND" | "methods::QUEUE_MESSAGE" | "methods::REPORT_TO_PARENT"
                | "wire::PEER_GIT_PUT" | "wire::PEER_GIT_APPLY" => continue,
                // Local-engine only: `with_remote_parent` skips it on a peer connection.
                "methods::GET_REMOTE_PARENT" => continue,
                // This profile's own ledger and price cache; not served to peers.
                "methods::GET_MODEL_STATS" | "methods::REFETCH_PRICING" => continue,
                other => panic!("{other} is sent by the MCP server but is neither a listed write nor a known peer read; add it to PEER_READ_ALLOWLIST or the write lists"),
            };
            assert!(
                writes.contains(&value) || mast_engine::peer_link::PEER_READ_ALLOWLIST.contains(&value),
                "{value} is sent to a peer but is not on PEER_READ_ALLOWLIST"
            );
        }
    }

    fn chat(id: &str, title: Option<&str>) -> Chat {
        Chat {
            id: id.into(),
            device_id: "dev".into(),
            title: title.map(str::to_owned),
            archived: false,
            cwd: None,
            branch: None,
            checkout_id: None,
            source_context: None,
            config: None,
            last_message_preview: None,
            last_message_at: None,
            created_at: Utc::now(),
            harness_session_id: None,
            harness_session_cwd: None,
            actual_model: None,
            scheduled_task: None,
            scheduled_task_info: None,
            standing_role_successor: None,
            launch_role: None,
            hand_off_from: None,
            handed_off_to: None,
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

    #[test]
    fn chat_resolution_prefers_id_then_prefix_then_title() {
        let chats = vec![
            chat("aaaa1111-1", Some("Fix login")),
            chat("aaaa2222-2", Some("Fix Login")),
            chat("bbbb3333-3", Some("Docs")),
        ];
        assert_eq!(
            resolve_chat_in(&chats, "bbbb3333-3").unwrap().id,
            "bbbb3333-3"
        );
        assert_eq!(resolve_chat_in(&chats, "bbbb").unwrap().id, "bbbb3333-3");
        assert_eq!(resolve_chat_in(&chats, "docs").unwrap().id, "bbbb3333-3");
        let err = resolve_chat_in(&chats, "aaaa").unwrap_err().to_string();
        assert!(err.contains("2 chats start with"), "{err}");
        let err = resolve_chat_in(&chats, "fix login")
            .unwrap_err()
            .to_string();
        assert!(err.contains("2 chats are titled"), "{err}");
        assert!(resolve_chat_in(&chats, "zzz").is_err());
    }

    fn space(id: &str, path: &str, name: Option<&str>) -> Space {
        Space {
            id: id.into(),
            device_id: "dev".into(),
            path: path.into(),
            name: name.map(str::to_owned),
            git_detected: true,
            git_checked_at: None,
            checkout_id: None,
            created_at: Utc::now(),
        }
    }

    #[test]
    fn space_resolution_accepts_id_path_name_or_suffix() {
        let spaces = vec![
            space("s1", "/home/u/GitHub/comet", None),
            space("s2", "/home/u/GitHub/comet-ios", Some("iOS")),
        ];
        assert_eq!(resolve_space_in(&spaces, "s2").unwrap().id, "s2");
        assert_eq!(
            resolve_space_in(&spaces, "/home/u/GitHub/comet")
                .unwrap()
                .id,
            "s1"
        );
        assert_eq!(resolve_space_in(&spaces, "ios").unwrap().id, "s2");
        assert_eq!(resolve_space_in(&spaces, "comet-ios").unwrap().id, "s2");
        // "comet" is the exact display name of s1 even though it is also a
        // substring of s2's path.
        assert_eq!(resolve_space_in(&spaces, "comet").unwrap().id, "s1");
        assert!(resolve_space_in(&spaces, "GitHub").is_err());
    }
}
