//! The engine side of an agent's write to a paired device (`peer_call`).
//!
//! The agent never dials the peer. The engine admits the call, records a write
//! durably before anything is sent, sends it as a keyed call on its own link,
//! and holds the calling chat's count until the peer has answered for it. The
//! peer's ledger (`peer_ledger`) is what makes "answered for it" mean the write
//! can no longer land.
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::Duration;

use mast_proto::peer_link::{self as wire, PeerCallOutcomeReply, PeerCallState};
use mast_proto::work_outline_user_actions::RequestOption;
use mast_rpc::{RpcClient, RpcError};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use tokio::sync::watch;

use crate::agent_tools::{AgentTokens, InFlightCall};
use crate::peer_link::{CLIENT_ENGINE_ASK, CLIENT_ENGINE_LINK};
use crate::peer_outbound::{self, SavedPeer};
use crate::work_outline_launch::WorkItemLaunchService;
use crate::workspace_host::WorkspaceHost;

/// Writes sent as keyed calls and recorded on this device until the peer answers.
const RECORDED: &[&str] = wire::PEER_KEYED_METHODS;
/// Calls sent as they are: staging chunks, a branch read, a preflight. They have
/// no effect to settle, so they are not recorded and hold nothing.
const UNRECORDED: &[&str] = &[
    wire::PEER_GIT_PUT,
    wire::PEER_GIT_BUNDLE,
    crate::peer_link::PEER_PREFLIGHT,
];
/// Reads, answered with the first frame of the watch (or the one reply).
const SNAPSHOTS: &[&str] = &[
    "WatchChats",
    "WatchSessions",
    "WatchSpaces",
    "WatchDevices",
    "WatchDocMessages",
    "WatchWorkOutline",
    "ListHarnesses",
    "ListModels",
    // The unary reads the branch tools make (a spec gap-fill, like PeerPreflight).
    "LocalDevice",
    "EngineInfo",
    wire::PEER_GIT_READ,
    wire::PEER_COMMAND_STATUS,
];
const UNARY_SNAPSHOTS: &[&str] = &[
    "ListHarnesses",
    "ListModels",
    "LocalDevice",
    "EngineInfo",
    wire::PEER_GIT_READ,
    wire::PEER_COMMAND_STATUS,
];

/// How long the engine waits for a keyed call's reply before it starts asking.
pub const CALL_TIMEOUT: Duration = Duration::from_secs(120);
/// How long a dial may take.
const DIAL_TIMEOUT: Duration = Duration::from_secs(10);
/// How long an outcome question or an ack may take.
const ASK_TIMEOUT: Duration = Duration::from_secs(20);
const SNAPSHOT_TIMEOUT: Duration = Duration::from_secs(30);
const FIRST_ASK: Duration = Duration::from_secs(1);
const MAX_ASK: Duration = Duration::from_secs(30);
/// Failed asks before the successor's transcript gets a notice, and before a Required Action.
const NOTICE_AFTER_ASKS: u32 = 5;
const REQUIRED_ACTION_AFTER_ASKS: u32 = 10;
/// The id of the Required Action's one option.
pub const ASK_AGAIN_OPTION: &str = "ask-again";

/// One write sent to a peer whose answer is not in yet.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CallRecord {
    pub key: String,
    pub peer: String,
    pub method: String,
    pub chat: String,
    pub started_at: i64,
}

#[derive(Debug, Default, Serialize, Deserialize)]
struct Records {
    #[serde(default)]
    records: Vec<CallRecord>,
}

#[derive(Debug, Clone, Copy)]
struct Timing {
    call_timeout: Duration,
    first_ask: Duration,
    max_ask: Duration,
}

/// The records of unresolved peer writes (`peer-calls.json`), counted by the
/// hand-off hold exactly like a call in flight.
pub struct PeerCallStore {
    path: PathBuf,
    records: Mutex<Vec<CallRecord>>,
    /// Peers whose `peer-keyed-call-v1` capability this process has seen.
    capable: Mutex<HashMap<String, bool>>,
    timing: Mutex<Timing>,
    ask_now: watch::Sender<u64>,
}

impl PeerCallStore {
    pub fn open(data_dir: &Path) -> std::io::Result<Arc<Self>> {
        let path = data_dir.join("peer-calls.json");
        let records = match std::fs::read(&path) {
            Ok(bytes) => {
                serde_json::from_slice::<Records>(&bytes)
                    .map_err(|e| {
                        std::io::Error::new(
                            std::io::ErrorKind::InvalidData,
                            format!("peer-calls.json is unreadable: {e}"),
                        )
                    })?
                    .records
            }
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Vec::new(),
            Err(e) => return Err(e),
        };
        Ok(Arc::new(Self {
            path,
            records: Mutex::new(records),
            capable: Mutex::new(HashMap::new()),
            timing: Mutex::new(Timing {
                call_timeout: CALL_TIMEOUT,
                first_ask: FIRST_ASK,
                max_ask: MAX_ASK,
            }),
            ask_now: watch::channel(0).0,
        }))
    }

    fn lock(&self) -> MutexGuard<'_, Vec<CallRecord>> {
        self.records.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// How many unresolved writes `chat` has.
    pub fn count(&self, chat: &str) -> usize {
        self.lock().iter().filter(|r| r.chat == chat).count()
    }

    pub fn records(&self) -> Vec<CallRecord> {
        self.lock().clone()
    }

    /// Write `record` durably. Nothing is sent before this returns.
    fn begin(&self, record: CallRecord) -> std::io::Result<()> {
        let mut records = self.lock();
        let mut next = records.clone();
        next.push(record);
        self.persist(&next)?;
        *records = next;
        Ok(())
    }

    /// The peer answered for `key`: it leaves the count.
    fn clear(&self, key: &str) {
        let mut records = self.lock();
        let next: Vec<CallRecord> = records.iter().filter(|r| r.key != key).cloned().collect();
        if next.len() == records.len() {
            return;
        }
        if let Err(error) = self.persist(&next) {
            // The record stays on disk; a restart asks about it once more and the
            // peer answers the same.
            tracing::warn!(%error, key, "could not rewrite peer-calls.json");
        }
        *records = next;
    }

    fn persist(&self, records: &[CallRecord]) -> std::io::Result<()> {
        use std::io::Write;
        let bytes = serde_json::to_vec_pretty(&Records {
            records: records.to_vec(),
        })?;
        let tmp = self.path.with_extension("json.tmp");
        let mut file = std::fs::File::create(&tmp)?;
        file.write_all(&bytes)?;
        file.sync_all()?;
        std::fs::rename(&tmp, &self.path)
    }

    fn timing(&self) -> Timing {
        *self.timing.lock().unwrap_or_else(|e| e.into_inner())
    }

    fn is_capable(&self, peer: &str) -> bool {
        self.capable
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .get(peer)
            .copied()
            .unwrap_or(false)
    }

    fn set_capable(&self, peer: &str, capable: bool) {
        let mut map = self.capable.lock().unwrap_or_else(|e| e.into_inner());
        if capable {
            map.insert(peer.to_owned(), true);
        } else {
            map.remove(peer);
        }
    }

    /// Ask every pending record's peer once more now.
    pub fn ask_again_now(&self) {
        self.ask_now.send_modify(|n| *n += 1);
    }

    #[doc(hidden)]
    pub fn set_timing_for_test(
        &self,
        call_timeout: Duration,
        first_ask: Duration,
        max_ask: Duration,
    ) {
        *self.timing.lock().unwrap_or_else(|e| e.into_inner()) = Timing {
            call_timeout,
            first_ask,
            max_ask,
        };
    }

    #[doc(hidden)]
    pub fn set_capability_for_test(&self, peer: &str, capable: bool) {
        self.set_capable(peer, capable);
    }
}

/// What the agent asked for.
#[derive(Debug, Clone)]
pub(crate) struct PeerCallArgs {
    pub peer: String,
    pub method: String,
    pub params: Value,
    pub snapshot: bool,
}

/// Everything a peer call and its asks need, owned, so a detached task can hold it.
#[derive(Clone)]
pub(crate) struct PeerCallCtx {
    data_dir: PathBuf,
    workspace: WorkspaceHost,
    launch: WorkItemLaunchService,
    store: Arc<PeerCallStore>,
}

fn failed(message: impl Into<String>) -> RpcError {
    RpcError::Failed(message.into())
}

fn upgrade_message(peer: &str) -> String {
    format!("Update Mast on {peer} to run agent writes through this device; reads still work")
}

impl PeerCallCtx {
    pub(crate) fn new(
        data_dir: &Path,
        workspace: WorkspaceHost,
        launch: WorkItemLaunchService,
        tokens: &Arc<AgentTokens>,
    ) -> std::io::Result<Self> {
        let store = tokens.peer_call_store(data_dir)?;
        Ok(Self {
            data_dir: data_dir.to_path_buf(),
            workspace,
            launch,
            store,
        })
    }

    /// Resume the outcome questions of every record left by a previous run. A
    /// call is never sent again.
    pub(crate) fn resume(&self) {
        for record in self.store.records() {
            let ctx = self.clone();
            tokio::spawn(async move { ctx.ask_until_answered(record).await });
        }
    }

    async fn saved(&self, name: &str) -> Result<SavedPeer, RpcError> {
        let dir = self.data_dir.clone();
        let links = tokio::task::spawn_blocking(move || peer_outbound::load_links(&dir))
            .await
            .map_err(|e| failed(e.to_string()))?
            .map_err(|e| failed(e.to_string()))?;
        links
            .peers
            .into_iter()
            .find(|p| p.name == name)
            .ok_or_else(|| {
                failed(format!(
                    "no paired device named {name:?}; add it with `mast peer add`"
                ))
            })
    }

    async fn dial(peer: &SavedPeer, tag: &str) -> Result<RpcClient, RpcError> {
        match tokio::time::timeout(
            DIAL_TIMEOUT,
            mast_rpc::connect_ws_peer(&peer.url, Some(&peer.token), Some(tag)),
        )
        .await
        {
            Ok(Ok(client)) => Ok(client),
            Ok(Err(e)) => Err(failed(format!(
                "paired device {:?} is unreachable: {e}",
                peer.name
            ))),
            Err(_) => Err(failed(format!(
                "paired device {:?} is unreachable: the connection timed out",
                peer.name
            ))),
        }
    }

    /// Run one admitted call. For a write the record, which holds the call on the
    /// chat's count, belongs to a detached task; this returns when the task has the peer's reply, or
    /// has started asking because the reply never came.
    pub(crate) async fn run(
        &self,
        guard: InFlightCall,
        chat: String,
        args: PeerCallArgs,
    ) -> Result<Value, RpcError> {
        let target = self.saved(&args.peer).await?;
        if args.snapshot {
            drop(guard);
            return self.snapshot(&target, &args).await;
        }
        if UNRECORDED.contains(&args.method.as_str()) {
            drop(guard);
            let client = Self::dial(&target, CLIENT_ENGINE_LINK).await?;
            return client.call(&args.method, args.params).await;
        }
        if !RECORDED.contains(&args.method.as_str()) {
            return Err(failed(format!(
                "{} cannot be sent to a paired device by an agent",
                args.method
            )));
        }
        let client = Self::dial(&target, CLIENT_ENGINE_LINK).await?;
        self.require_keyed_support(&target, &client).await?;
        let record = CallRecord {
            key: uuid::Uuid::new_v4().simple().to_string(),
            peer: args.peer.clone(),
            method: args.method.clone(),
            chat,
            started_at: chrono::Utc::now().timestamp_millis(),
        };
        let store = self.store.clone();
        let begun = record.clone();
        tokio::task::spawn_blocking(move || store.begin(begun))
            .await
            .map_err(|e| failed(e.to_string()))?
            .map_err(|e| failed(format!("could not record the call before sending it: {e}")))?;
        // The record now holds the call on the chat's count, so the guard would count it twice.
        drop(guard);
        let (reply_tx, reply_rx) = tokio::sync::oneshot::channel();
        let ctx = self.clone();
        tokio::spawn(async move {
            ctx.send_and_settle(record, client, target, args, reply_tx)
                .await
        });
        reply_rx.await.unwrap_or_else(|_| {
            Err(failed(
                "the engine stopped before the peer answered; its answer is being asked for",
            ))
        })
    }

    async fn require_keyed_support(
        &self,
        target: &SavedPeer,
        client: &RpcClient,
    ) -> Result<(), RpcError> {
        if self.store.is_capable(&target.name) {
            return Ok(());
        }
        let info: mast_proto::EngineInfo = serde_json::from_value(
            client
                .call(mast_rpc::methods::ENGINE_INFO, serde_json::json!({}))
                .await?,
        )
        .map_err(|e| failed(format!("bad engine info from {:?}: {e}", target.name)))?;
        if !info.supports(mast_proto::capabilities::PEER_KEYED_CALL_V1) {
            return Err(failed(upgrade_message(&target.name)));
        }
        self.store.set_capable(&target.name, true);
        Ok(())
    }

    /// A read: the first frame of a watch, or the one reply. Admitted, never counted or recorded.
    async fn snapshot(&self, target: &SavedPeer, args: &PeerCallArgs) -> Result<Value, RpcError> {
        if !SNAPSHOTS.contains(&args.method.as_str()) {
            return Err(failed(format!(
                "{} is not a read an agent can ask a paired device for",
                args.method
            )));
        }
        let client = Self::dial(target, CLIENT_ENGINE_LINK).await?;
        let read = async {
            if UNARY_SNAPSHOTS.contains(&args.method.as_str()) {
                return client.call(&args.method, args.params.clone()).await;
            }
            let mut frames = client.subscribe(&args.method, args.params.clone()).await?;
            frames.recv().await.ok_or(RpcError::Closed)
        };
        tokio::time::timeout(SNAPSHOT_TIMEOUT, read)
            .await
            .unwrap_or_else(|_| {
                Err(failed(format!(
                    "paired device {:?} did not answer in time",
                    target.name
                )))
            })
    }

    /// The detached task of one recorded write.
    async fn send_and_settle(
        &self,
        record: CallRecord,
        client: RpcClient,
        target: SavedPeer,
        args: PeerCallArgs,
        reply: tokio::sync::oneshot::Sender<Result<Value, RpcError>>,
    ) {
        let keyed = serde_json::to_value(wire::PeerKeyedCallParams {
            key: record.key.clone(),
            method: args.method.clone(),
            params: args.params.clone(),
        })
        .unwrap_or(Value::Null);
        let timeout = self.store.timing().call_timeout;
        let outcome =
            tokio::time::timeout(timeout, client.call(wire::PEER_KEYED_CALL, keyed)).await;
        match outcome {
            Ok(Ok(value)) => {
                self.clear_and_ack(&record, &client).await;
                let _ = reply.send(Ok(value));
            }
            // The peer's own handler (or its admission) answered with an error: it ran, or it
            // refused the call before running it. Either way the call is settled.
            Ok(Err(RpcError::Failed(message))) | Ok(Err(RpcError::BadParams(message))) => {
                self.clear_and_ack(&record, &client).await;
                let _ = reply.send(Err(failed(message)));
            }
            // An old peer answered method-not-found: the inner method is only a parameter and was
            // never dispatched, so nothing ran. There is no bare-method fallback.
            Ok(Err(RpcError::UnknownMethod(_))) => {
                self.store.set_capable(&target.name, false);
                self.store.clear(&record.key);
                let _ = reply.send(Err(failed(upgrade_message(&target.name))));
            }
            // A dropped link, a transport error or the timeout: the call may have landed.
            Ok(Err(_)) | Err(_) => {
                drop(client);
                let _ = reply.send(Err(failed(format!(
                    "the call to {:?} may or may not have landed: its outcome is unknown and Mast keeps asking the peer until it answers. Do not retry it blindly",
                    target.name
                ))));
                self.ask_until_answered(record).await;
            }
        }
    }

    async fn clear_and_ack(&self, record: &CallRecord, client: &RpcClient) {
        self.store.clear(&record.key);
        let ack = client.call(
            wire::PEER_CALL_ACK,
            serde_json::json!({ "key": record.key }),
        );
        let _ = tokio::time::timeout(ASK_TIMEOUT, ack).await;
    }

    /// Ask the peer what became of `record` until it answers. Only the owner's answer
    /// ends it: `applied`, `refused` or `settled`. A notice and a Required Action are
    /// raised on the way, and neither releases anything.
    pub(crate) async fn ask_until_answered(&self, record: CallRecord) {
        let timing = self.store.timing();
        let mut wait = timing.first_ask;
        let mut failed_asks = 0u32;
        let mut generation = 0u32;
        let mut ask_now = self.store.ask_now.subscribe();
        loop {
            match self.ask_once(&record).await {
                Ok(true) => return,
                Ok(false) => {}
                Err(_) => {
                    failed_asks += 1;
                    if failed_asks == NOTICE_AFTER_ASKS {
                        self.notify(&record, failed_asks);
                    }
                    if failed_asks >= REQUIRED_ACTION_AFTER_ASKS {
                        self.raise_if_needed(&record, &mut generation);
                    }
                }
            }
            tokio::select! {
                _ = tokio::time::sleep(wait) => {}
                _ = ask_now.changed() => {}
            }
            wait = (wait * 2).min(timing.max_ask);
        }
    }

    /// One outcome question. `Ok(true)` means the peer answered for the call and it is cleared.
    async fn ask_once(&self, record: &CallRecord) -> Result<bool, RpcError> {
        let target = self.saved(&record.peer).await?;
        let client = Self::dial(&target, CLIENT_ENGINE_ASK).await?;
        let reply = tokio::time::timeout(
            ASK_TIMEOUT,
            client.call(
                wire::PEER_CALL_OUTCOME,
                serde_json::json!({ "key": record.key }),
            ),
        )
        .await
        .map_err(|_| failed("the outcome question timed out"))??;
        let answer: PeerCallOutcomeReply =
            serde_json::from_value(reply).map_err(|e| failed(format!("bad outcome reply: {e}")))?;
        match answer.state {
            // Draining: the writes the pairing admitted are still running.
            PeerCallState::Pending | PeerCallState::PairingRevoking => Ok(false),
            PeerCallState::Applied
            | PeerCallState::Refused
            | PeerCallState::Settled
            | PeerCallState::PairingRevoked => {
                self.clear_and_ack(record, &client).await;
                Ok(true)
            }
        }
    }

    /// The chat that now owns this write's consequences: the successor of a handed-off chat.
    fn owner_chat(&self, record: &CallRecord) -> String {
        self.workspace
            .superseded_by(&record.chat)
            .unwrap_or_else(|| record.chat.clone())
    }

    fn notify(&self, record: &CallRecord, asks: u32) {
        let text = format!(
            "A {} sent to {:?} by chat {} has an unknown outcome and the peer has not answered {asks} asks. The chat stays held until the peer answers.",
            record.method, record.peer, record.chat
        );
        if let Err(error) = self.launch.notify_chat(
            &self.owner_chat(record),
            &format!("peer-call-notice-{}", record.key),
            &text,
        ) {
            tracing::warn!(%error, key = %record.key, "could not post the peer call notice");
        }
    }

    /// Raise the "Ask again now" request, or, when the user already answered the
    /// last one, ask once more right away and raise the next. Returns whether one was raised.
    fn raise_if_needed(&self, record: &CallRecord, generation: &mut u32) -> bool {
        let owner = self.owner_chat(record);
        let Some(chat) = self.workspace.chat(&owner).ok().flatten() else {
            return false;
        };
        let Some(space) = chat.space_id else {
            return false;
        };
        let snapshot =
            mast_doc::materialize_work_outline(&space, &self.workspace.work_outline_inputs(&space));
        let Some(item) = snapshot
            .assignments
            .iter()
            .find(|a| a.chat_id == owner)
            .and_then(|a| a.work_item_id.clone())
        else {
            return false;
        };
        let key = format!("peer-call-unknown:{}:{}", record.key, generation);
        match self.launch.request_is_open(&space, &key) {
            Some(true) => return false,
            Some(false) => {
                // Answered: the extra ask happens now, and the next request is for the next round.
                self.store.ask_again_now();
                *generation += 1;
            }
            None => {}
        }
        let key = format!("peer-call-unknown:{}:{}", record.key, generation);
        if self.launch.request_is_open(&space, &key).is_some() {
            return false;
        }
        let options = vec![RequestOption {
            id: ASK_AGAIN_OPTION.into(),
            label: "Ask again now".into(),
            detail: None,
            recommended: true,
        }];
        let text = format!(
            "A peer write by the previous chat has an unknown outcome and {:?} cannot be reached",
            record.peer
        );
        let info = format!(
            "Chat {} sent a {} to {:?} and never saw its answer. This chat stays held until {:?} answers for it. \
             Bring the peer up, update it if it lacks keyed-call support, or revoke this pairing on the peer, which fences the write at its owner. \
             Choosing Ask again now only asks once more; it never releases the hold.",
            record.chat, record.method, record.peer, record.peer
        );
        match self
            .launch
            .raise_request_with_options(&item, &text, &info, &key, options)
        {
            Ok(()) => true,
            Err(error) => {
                tracing::warn!(%error, key = %record.key, "could not raise the peer call Required Action");
                false
            }
        }
    }
}
