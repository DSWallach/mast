//! Paired peers: other Mast engines allowed to drive this one over a direct link.
//!
//! The listener behind this module is opt-in and carries no hosted relay and no
//! sign-in. A peer proves itself with a bearer token it received at pairing.
//! Pairing works like the iOS companion bridge: the owner opens a one-time code
//! (about 244 random bits, five minutes, five attempts, consumed on first
//! success), the peer trades it for a device token of the same strength, and
//! only the token's hash is stored. Tokens expire after 30 days absolute or 7
//! days idle and can be revoked, which also closes the sockets that peer holds.
//!
//! A paired peer reaches [`PeerGate`], not the whole service: only the methods
//! (and, for `Mutate` and `QueueCommand`, only the operations) the unscoped MCP
//! server uses to drive chats. Workspace files, terminals, project actions,
//! settings, device routing (`targetDeviceId`) and the human-only methods are
//! not on the list. Anything that can start an agent here can run code as this
//! user, so the gate limits accidental reach (a `.env` read, a hop to another
//! device on this account), not a hostile paired device. Use it on an engine
//! that is signed out; a synced engine would also sync what a peer writes.
use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use async_trait::async_trait;
use base64::Engine as _;
use futures::StreamExt;
use futures::stream::BoxStream;
use mast_proto::peer_link as wire;
use mast_rpc::{PeerAuthenticator, PeerSession, RpcError, RpcReply, RpcService, methods};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use tokio::sync::{Notify, OnceCell};

/// Method a not-yet-paired caller may use once, to trade a pairing code for a token.
pub const PEER_PAIR_METHOD: &str = "PeerPair";
/// Bearer prefix that marks a handshake as a pairing attempt.
pub const PAIRING_PREFIX: &str = "pair-";

const PAIRING_TTL_MS: i64 = 5 * 60 * 1000;
const PAIRING_ATTEMPTS: u32 = 5;
const TOKEN_ABSOLUTE_MS: i64 = 30 * 24 * 60 * 60 * 1000;
const TOKEN_IDLE_MS: i64 = 7 * 24 * 60 * 60 * 1000;
/// A peer's idle clock is refreshed at most this often.
const TOUCH_INTERVAL_MS: i64 = 60 * 1000;
/// How long a peer's view of its own access (scope, chats) may be reused.
const ACCESS_CACHE: Duration = Duration::from_secs(1);
/// How often an open transcript watch checks that its peer may still read the chat.
const WATCH_RECHECK: Duration = Duration::from_secs(1);
/// Chats one peer may own, and reports waiting for it to collect.
const MAX_PEER_CHATS: usize = 1000;
const MAX_PENDING_REPORTS: usize = 200;
/// An identical report from one chat within this long of the first is a retry of it.
const REPORT_DEDUPE_MS: i64 = 45_000;
/// Fingerprints kept for that check, across all chats.
const MAX_RECENT_REPORTS: usize = 500;
const STATE_FILE: &str = "peer-devices.json";
const LOCK_FILE: &str = "peer-devices.lock";

/// What the unscoped MCP server calls (`mast_mcp::Mast`), and nothing else.
pub const PEER_METHODS: &[&str] = &[
    methods::LOCAL_DEVICE,
    methods::ENGINE_INFO,
    methods::WATCH_DEVICES,
    methods::WATCH_SPACES,
    methods::WATCH_CHATS,
    methods::WATCH_SESSIONS,
    methods::WATCH_DOC_MESSAGES,
    methods::LIST_HARNESSES,
    methods::LIST_MODELS,
    methods::MUTATE,
    methods::QUEUE_COMMAND,
    methods::QUEUE_MESSAGE,
    // Answered by the gate itself, for the authenticated peer only.
    PEER_PREFLIGHT,
    wire::PEER_GIT_PUT,
    wire::PEER_GIT_APPLY,
    wire::PEER_GIT_BUNDLE,
    wire::PEER_GIT_READ,
    wire::PEER_REPORTS,
    wire::PEER_REPORTS_ACK,
    wire::PEER_LEAD_CREATE,
    wire::PEER_LEADS,
    wire::PEER_COMMAND_STATUS,
];

/// Handshake tag of the engine's own peer links (`peer_call`, Lead launch,
/// report collection, command status, polling): allowed every method in
/// [`PEER_METHODS`].
pub const CLIENT_ENGINE_LINK: &str = "engine-link";
/// Handshake tag of `mast mcp --peer`: the read allowlist only.
pub const CLIENT_MCP: &str = "mcp";
/// The engine's outcome asks: like [`CLIENT_ENGINE_LINK`], and also admitted when
/// the pairing is revoking or revoked, so the caller can read the terminal
/// answer instead of a bare 401. Such a session answers asks and acks only.
pub const CLIENT_ENGINE_ASK: &str = "engine-link-ask";

/// What a connection that is not a known writer may call: the reads `mast mcp
/// --peer` makes. Everything else is refused by default, so a mutating peer
/// method added later is closed until it is allowed to a known writer.
pub const PEER_READ_ALLOWLIST: &[&str] = &[
    methods::LOCAL_DEVICE,
    methods::ENGINE_INFO,
    methods::WATCH_DEVICES,
    methods::WATCH_SPACES,
    methods::WATCH_CHATS,
    methods::WATCH_SESSIONS,
    methods::WATCH_DOC_MESSAGES,
    methods::WATCH_WORK_OUTLINE,
    methods::LIST_HARNESSES,
    methods::LIST_MODELS,
    wire::PEER_GIT_BUNDLE,
    wire::PEER_GIT_READ,
    wire::PEER_COMMAND_STATUS,
];

/// The route message a read-only connection gets for a method it may not call.
fn route_message(method: &str) -> String {
    format!(
        "{method} is not available on this connection: a direct peer registration is read-only. \
         Run peer writes through the `peer` argument of the `mast-agent` server."
    )
}

/// What a connection declared about itself at the handshake.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum PeerClient {
    /// The engine's own link (and an in-process gate): every peer method.
    EngineLink,
    /// `mast mcp --peer`, or a client that sent no tag: the read allowlist.
    ReadOnly,
}

impl PeerClient {
    fn from_tag(tag: Option<&str>) -> Self {
        match tag {
            Some(CLIENT_ENGINE_LINK | CLIENT_ENGINE_ASK) => Self::EngineLink,
            _ => Self::ReadOnly,
        }
    }

    fn may_call(self, method: &str) -> bool {
        self == Self::EngineLink || PEER_READ_ALLOWLIST.contains(&method)
    }
}

/// `Mutate` operations the MCP server sends (create, rename and archive a chat).
const PEER_MUTATE_OPS: &[&str] = &["createChat", "renameChat", "setChatArchived"];
/// `QueueCommand` kinds the MCP server sends (send, steer, interrupt, answer).
const PEER_COMMAND_KINDS: &[&str] = &["run", "steer", "autoMessage", "interrupt", "respondInput", "respondLiveInput"];

pub(crate) fn now_ms() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis() as i64)
        .unwrap_or(0)
}

fn hash(secret: &str) -> String {
    format!("{:x}", Sha256::digest(secret.as_bytes()))
}

/// Two v4 UUIDs: 244 random bits from the OS generator (as agent tokens are minted).
fn random_secret() -> String {
    format!("{}{}", uuid::Uuid::new_v4().simple(), uuid::Uuid::new_v4().simple())
}

/// How much of this device a paired peer may reach.
///
/// `own` peers see and drive only the chats they created through the link.
/// `all` is how every pairing worked before scopes existed: a peer with no
/// recorded scope keeps it, so an upgrade neither breaks nor widens a live link.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum PeerScope {
    #[default]
    All,
    Own,
}

impl PeerScope {
    pub fn parse(text: &str) -> Option<Self> {
        match text {
            "all" => Some(Self::All),
            "own" => Some(Self::Own),
            _ => None,
        }
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Self::All => "all",
            Self::Own => "own",
        }
    }
}

pub const PEER_PREFLIGHT: &str = "PeerPreflight";

/// Snapshot of the one device-wide Cargo slot used by remote-cargo.sh.
fn available_build_slots(lock_path: &Path) -> std::io::Result<u8> {
    let mut options = std::fs::OpenOptions::new();
    options.read(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK);
    }
    let lock = match options.open(lock_path) {
        Ok(file) => file,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(1),
        Err(error) => return Err(error),
    };
    if !lock.metadata()?.is_file() {
        return Err(std::io::Error::other("device lock must be a regular file"));
    }
    match lock.try_lock_shared() {
        Ok(()) => Ok(1),
        Err(std::fs::TryLockError::WouldBlock) => Ok(0),
        Err(std::fs::TryLockError::Error(error)) => Err(error),
    }
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum PeerPostureCeiling {
    #[default]
    Ask,
    Rules,
    Auto,
}

fn optional_bool(config: &serde_json::Value, key: &str) -> Result<bool, String> {
    match config.get(key) {
        None | Some(serde_json::Value::Null) => Ok(false),
        Some(serde_json::Value::Bool(value)) => Ok(*value),
        Some(_) => Err(format!("{key} must be a boolean")),
    }
}

fn is_decline_option(option: &str) -> bool {
    matches!(option.trim().to_ascii_lowercase().as_str(), "no" | "decline" | "cancel")
}

/// Match `answer` against `question.options` the same way `validate_input_answers`
/// does (case-insensitive exact label match, single label unless multi-select),
/// and accept it as a decline only when every matched option is a deny/decline choice.
fn is_decline_answer_for_question(
    question: &mast_proto::UserInputQuestion,
    answer: &mast_proto::UserInputAnswer,
) -> bool {
    if answer.labels.is_empty() || (!question.multi_select && answer.labels.len() > 1) {
        return false;
    }
    answer.labels.iter().all(|label| {
        question
            .options
            .iter()
            .find(|option| option.eq_ignore_ascii_case(label))
            .is_some_and(|option| is_decline_option(option))
    })
}

/// Decide approval-ness from structured approval metadata (matching the engine's
/// `UserInputQuestion::is_approval` predicate), never from free-form header text.
fn is_approval_question(question: &mast_proto::UserInputQuestion) -> bool {
    question.is_approval()
        || question.options.iter().any(|option| mast_proto::is_always_allow_label(option))
}

impl PeerPostureCeiling {
    fn vet(self, config: &serde_json::Value) -> Result<(), String> {
        if optional_bool(config, "autoApprove")? && self != Self::Auto {
            return Err("autoApprove exceeds the paired peer's posture ceiling".into());
        }
        if optional_bool(config, "approvalRules")? && self == Self::Ask {
            return Err("approvalRules exceeds the paired peer's posture ceiling".into());
        }
        // These requests run in the receiver's environment. Never accept an
        // explicit target directory or process environment from the sender.
        if ["env", "environment", "cargoTargetDir", "CARGO_TARGET_DIR"].iter().any(|key| config.get(key).is_some()) {
            return Err("a paired peer cannot replace the host build environment".into());
        }
        Ok(())
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PairedPeer {
    pub id: String,
    pub label: String,
    pub token_hash: String,
    pub created_at_ms: i64,
    pub last_used_ms: i64,
    #[serde(default)]
    pub scope: PeerScope,
    #[serde(default)]
    pub max_posture: PeerPostureCeiling,
}

/// A chat a peer created through the link, and where its reports go.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
struct PeerChat {
    peer_id: String,
    chat_id: String,
    /// The parent chat on the peer's own device, kept as an opaque id: it is
    /// never looked up here, and reports for it only ever go back to this peer.
    #[serde(default)]
    remote_parent: Option<String>,
    /// Set when the peer's Manager started this chat as a Lead (its work item,
    /// in the Manager's registry, kept as an opaque id).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    lead_item_id: Option<String>,
    /// The paths the Lead's lease covers, as the Manager named them.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    lead_owned_paths: Vec<String>,
    created_at_ms: i64,
}

/// A Lead a paired Manager asks this device to run.
#[derive(Debug, Clone)]
pub struct PeerLeadClaim {
    pub item_id: String,
    pub owned_paths: Vec<String>,
}

/// A worker report waiting for its peer to collect it.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
struct StoredReport {
    peer_id: String,
    #[serde(flatten)]
    item: wire::PeerReportItem,
}

/// What a queued report looked like, kept briefly (also after it was collected)
/// so the same report sent again is recognized as one report.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
struct RecentReport {
    chat_id: String,
    digest: String,
    at_ms: i64,
}

/// What one peer may reach right now.
#[derive(Debug, Clone)]
pub struct PeerAccess {
    max_posture: PeerPostureCeiling,
    scope: PeerScope,
    chats: Arc<HashSet<String>>,
}

impl PeerAccess {
    /// Whether the peer may read or drive this chat.
    pub fn allows(&self, chat_id: &str) -> bool {
        self.scope == PeerScope::All || self.chats.contains(chat_id)
    }

    fn created(&self, chat_id: &str) -> bool {
        self.chats.contains(chat_id)
    }

    pub fn scope(&self) -> PeerScope {
        self.scope
    }
}

/// Where a worker report goes when its chat has no parent on this device.
pub trait RemoteReportSink: Send + Sync {
    /// Queue `text` for the chat's remote parent. `None` means the chat has
    /// none, so the caller keeps its normal path.
    fn report(&self, chat_id: &str, title: Option<&str>, text: &str) -> Option<Result<mast_proto::ReportToParentResult, String>>;
    /// The paired device and the chat on it that `chat_id`'s reports go to.
    fn remote_parent_of(&self, _chat_id: &str) -> Option<(String, String)> { None }
    /// [`Self::report`] where `done` says the chat finished (a report with a
    /// completion): a Lead's digest then reads `Done`.
    fn report_status(&self, chat_id: &str, title: Option<&str>, text: &str, _done: bool) -> Option<Result<mast_proto::ReportToParentResult, String>> {
        self.report(chat_id, title, text)
    }
    /// The work item a paired Manager started `chat_id` as a Lead for, if it did.
    fn lead_item_of(&self, _chat_id: &str) -> Option<String> { None }
    /// A Lead a paired Manager started here handed off to `to`: the successor
    /// takes over the Lead's role (item, lease, parent on the Manager's device)
    /// and `from` stops holding it. `Ok(true)` when the role moved now; `Ok(false)`
    /// when there was nothing to move (not a Lead, or already moved by an earlier try).
    fn transfer_lead(&self, _from: &str, _to: &str) -> Result<bool, String> { Ok(false) }
}

impl PairedPeer {
    fn expired(&self, now: i64) -> bool {
        now - self.created_at_ms > TOKEN_ABSOLUTE_MS || now - self.last_used_ms > TOKEN_IDLE_MS
    }
}

#[derive(Debug, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
struct PeerState {
    #[serde(default)]
    peers: Vec<PairedPeer>,
    #[serde(default)]
    chats: Vec<PeerChat>,
    #[serde(default)]
    reports: Vec<StoredReport>,
    #[serde(default)]
    recent: Vec<RecentReport>,
    /// The open pairing window, if any. Kept in the file so `mast peer pair`
    /// (a separate process) can open it for the running engine.
    #[serde(default)]
    pairing: Option<Pairing>,
}

impl PeerState {
    /// Drop chats and reports whose peer is no longer paired.
    fn forget_orphans(&mut self) {
        let PeerState { peers, chats, reports, recent, .. } = self;
        let ids: HashSet<&str> = peers.iter().map(|p| p.id.as_str()).collect();
        chats.retain(|c| ids.contains(c.peer_id.as_str()));
        reports.retain(|r| ids.contains(r.peer_id.as_str()));
        recent.retain(|r| chats.iter().any(|c| c.chat_id == r.chat_id));
    }
}

/// The peers `key` names: an exact id wins over a label that happens to equal
/// it, then labels, then an id prefix of 8+ characters. More than one match is an error.
fn resolve_peer(state: &PeerState, key: &str) -> Result<Vec<String>, String> {
    let by_id: Vec<String> = state.peers.iter().filter(|p| p.id == key).map(|p| p.id.clone()).collect();
    let matches: Vec<String> = if by_id.len() == 1 {
        by_id
    } else {
        state
            .peers
            .iter()
            .filter(|p| p.label == key || (key.len() >= 8 && p.id.starts_with(key)))
            .map(|p| p.id.clone())
            .collect()
    };
    if matches.len() > 1 {
        return Err(format!("{key} matches {} peers; use the id", matches.len()));
    }
    Ok(matches)
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
struct Pairing {
    code_hash: String,
    expires_at_ms: i64,
    attempts: u32,
}

/// The paired peers of this engine, persisted at `{data_dir}/peer-devices.json`.
///
/// The file is the source of truth. Writers (the engine and `mast peer ...`)
/// take an advisory lock, re-read, change and atomically replace it; readers
/// just read. A file that cannot be read or parsed means nobody is paired, so
/// damage fails closed. [`PeerRegistry::sweep`] closes the sockets of peers
/// that were revoked or expired.
pub struct PeerRegistry {
    data_dir: PathBuf,
    path: PathBuf,
    lock_path: PathBuf,
    /// One entry per open peer socket: the peer id and the signal that closes it.
    live: Mutex<Vec<(String, Arc<Notify>)>>,
    access: Mutex<HashMap<String, (Instant, PeerAccess)>>,
    /// The keyed-call ledger. Only the engine that serves the listener starts
    /// it (`mast peer ...` never does), so the CLI does not take its lock.
    ledger: Mutex<Option<Arc<crate::peer_ledger::PeerLedger>>>,
}

impl PeerRegistry {
    pub fn open(data_dir: &Path) -> std::io::Result<Arc<Self>> {
        let registry = Arc::new(Self {
            data_dir: data_dir.to_path_buf(),
            path: data_dir.join(STATE_FILE),
            lock_path: data_dir.join(LOCK_FILE),
            live: Mutex::new(Vec::new()),
            access: Mutex::new(HashMap::new()),
            ledger: Mutex::new(None),
        });
        // A corrupt file is a startup error, not a silent empty list.
        registry.read_state()?;
        Ok(registry)
    }

    /// Open the keyed-call ledger: take its exclusive lock, settle the keys a
    /// previous run left `running`, and reconcile its pairings with this
    /// registry. A listener binds only after this has returned.
    pub fn start_ledger(&self) -> std::io::Result<Arc<crate::peer_ledger::PeerLedger>> {
        let mut slot = self.ledger.lock().unwrap();
        if let Some(ledger) = slot.as_ref() {
            return Ok(ledger.clone());
        }
        let ledger = crate::peer_ledger::PeerLedger::open(&self.data_dir)?;
        ledger.reconcile(&self.paired_hashes());
        *slot = Some(ledger.clone());
        Ok(ledger)
    }

    pub fn ledger(&self) -> Option<Arc<crate::peer_ledger::PeerLedger>> {
        self.ledger.lock().unwrap().clone()
    }

    fn paired_hashes(&self) -> Vec<(String, String)> {
        let now = now_ms();
        self.state_or_deny_all().peers.iter().filter(|p| !p.expired(now)).map(|p| (p.id.clone(), p.token_hash.clone())).collect()
    }

    /// Let the ledger see who is still paired: a pairing that is gone starts
    /// to revoke, and one with nothing running becomes revoked.
    fn reconcile_ledger(&self) {
        if let Some(ledger) = self.ledger() {
            ledger.reconcile(&self.paired_hashes());
        }
    }

    fn read_state(&self) -> std::io::Result<PeerState> {
        match std::fs::read(&self.path) {
            Ok(bytes) => serde_json::from_slice(&bytes).map_err(|e| std::io::Error::new(std::io::ErrorKind::InvalidData, e)),
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(PeerState::default()),
            Err(err) => Err(err),
        }
    }

    /// Readable state, or an empty one (nobody paired) when the file is damaged.
    fn state_or_deny_all(&self) -> PeerState {
        self.read_state().unwrap_or_else(|err| {
            tracing::warn!(error = %err, "peer-devices.json is unreadable; treating every peer as unpaired");
            PeerState::default()
        })
    }

    /// Change the file under the advisory lock: re-read, apply `change`, replace atomically.
    fn update<T>(&self, change: impl FnOnce(&mut PeerState) -> T) -> std::io::Result<T> {
        let lock = std::fs::OpenOptions::new()
            .create(true)
            .truncate(false)
            .write(true)
            .open(&self.lock_path)?;
        lock.lock()?;
        let mut state = self.read_state()?;
        let out = change(&mut state);
        let bytes = serde_json::to_vec_pretty(&state).map_err(std::io::Error::other)?;
        let temp = self
            .path
            .with_extension(format!("json.tmp-{}-{}", std::process::id(), uuid::Uuid::new_v4().simple()));
        write_private(&temp, &bytes)?;
        std::fs::rename(&temp, &self.path)?;
        #[cfg(unix)]
        if let Some(dir) = self.path.parent().and_then(|d| std::fs::File::open(d).ok()) {
            let _ = dir.sync_all();
        }
        Ok(out)
    }

    /// Close the sockets of peers that are no longer paired (revoked from another
    /// process, expired, or wiped by damage) and forget their expired records.
    pub fn sweep(&self) {
        let now = now_ms();
        let state = self.state_or_deny_all();
        let expired: Vec<String> = state.peers.iter().filter(|p| p.expired(now)).map(|p| p.id.clone()).collect();
        if !expired.is_empty() {
            let _ = self.update(|state| {
                state.peers.retain(|p| !p.expired(now));
                state.forget_orphans();
            });
            self.forget_peers(&expired);
        }
        let live_ids: Vec<&str> = state.peers.iter().filter(|p| !p.expired(now)).map(|p| p.id.as_str()).collect();
        let mut live = self.live.lock().unwrap();
        live.retain(|(id, notify)| {
            let keep = live_ids.contains(&id.as_str());
            if !keep {
                notify.notify_one();
            }
            // A socket that already ended holds the only other reference.
            keep && Arc::strong_count(notify) > 1
        });
        drop(live);
        self.reconcile_ledger();
        if let Some(ledger) = self.ledger() {
            ledger.prune(now);
        }
    }

    /// Open a one-time pairing window and return the code to type on the peer.
    pub fn open_pairing(&self) -> std::io::Result<String> {
        let code = random_secret();
        let pairing = Pairing { code_hash: hash(&code), expires_at_ms: now_ms() + PAIRING_TTL_MS, attempts: 0 };
        self.update(|state| state.pairing = Some(pairing))?;
        Ok(code)
    }

    /// Whether a pairing window is open right now.
    fn pairing_open(&self) -> bool {
        self.state_or_deny_all()
            .pairing
            .is_some_and(|p| now_ms() <= p.expires_at_ms && p.attempts < PAIRING_ATTEMPTS)
    }

    /// Trade a pairing code for a device token. The code is consumed on success
    /// and the window closes after too many wrong tries or when it expires.
    fn redeem(&self, code: &str, label: &str) -> Result<String, String> {
        let now = now_ms();
        let token = random_secret();
        let peer = PairedPeer {
            id: uuid::Uuid::new_v4().to_string(),
            label: label.trim().chars().take(80).collect(),
            token_hash: hash(&token),
            created_at_ms: now,
            last_used_ms: now,
            // A new pairing starts narrow: it drives only the chats it creates.
            scope: PeerScope::Own,
            max_posture: PeerPostureCeiling::Ask,
        };
        let outcome = self
            .update(|state| {
                let Some(pairing) = state.pairing.as_mut() else {
                    return Err("pairing is not open".to_string());
                };
                if now > pairing.expires_at_ms {
                    state.pairing = None;
                    return Err("pairing code expired".to_string());
                }
                pairing.attempts += 1;
                if hash(code) != pairing.code_hash {
                    if pairing.attempts >= PAIRING_ATTEMPTS {
                        state.pairing = None;
                    }
                    return Err("wrong pairing code".to_string());
                }
                state.pairing = None;
                state.peers.push(peer);
                Ok(())
            })
            .map_err(|e| format!("could not save the pairing: {e}"))?;
        // The ledger learns the pairing now, so a revocation before its first call still ends it
        // there and its asks get a terminal answer instead of a bare 401.
        self.reconcile_ledger();
        outcome.map(|()| token)
    }

    pub fn list(&self) -> Vec<PairedPeer> {
        self.state_or_deny_all().peers
    }

    /// Remove a peer (by id, label, or an id prefix of 8+ characters) and close
    /// its sockets. Its chats stay on this device; its undelivered reports are dropped.
    pub fn revoke(&self, key: &str) -> Result<usize, String> {
        let removed = self
            .update(|state| {
                let matches = resolve_peer(state, key)?;
                state.peers.retain(|p| !matches.contains(&p.id));
                state.forget_orphans();
                Ok::<_, String>(matches)
            })
            .map_err(|e| format!("could not save: {e}"))??;
        self.reconcile_ledger();
        self.close_sockets(|id| removed.iter().any(|r| r == id));
        self.forget_peers(&removed);
        Ok(removed.len())
    }

    /// Change what a peer may reach (by id, label, or id prefix). Takes effect
    /// on the running engine within a second, with no reconnect.
    pub fn set_scope(&self, key: &str, scope: PeerScope) -> Result<usize, String> {
        self.edit_peer(key, |peer| peer.scope = scope)
    }

    pub fn set_posture(&self, key: &str, ceiling: PeerPostureCeiling) -> Result<usize, String> {
        self.edit_peer(key, |peer| peer.max_posture = ceiling)
    }

    fn edit_peer(&self, key: &str, edit: impl Fn(&mut PairedPeer)) -> Result<usize, String> {
        let changed = self
            .update(|state| {
                let matches = resolve_peer(state, key)?;
                for peer in state.peers.iter_mut().filter(|p| matches.contains(&p.id)) {
                    edit(peer);
                }
                Ok::<_, String>(matches)
            })
            .map_err(|e| format!("could not save: {e}"))??;
        self.access.lock().unwrap().clear();
        Ok(changed.len())
    }

    /// Forget what is cached or scratch for peers that are gone.
    fn forget_peers(&self, ids: &[String]) {
        let mut access = self.access.lock().unwrap();
        for id in ids {
            access.remove(id);
            crate::peer_git::remove_peer_transfers(&self.transfers_root(), id);
        }
    }

    /// Where bundles in flight are kept.
    pub fn transfers_root(&self) -> PathBuf {
        self.data_dir.join("peer-transfers")
    }

    /// Revoke every peer.
    pub fn revoke_all(&self) -> std::io::Result<usize> {
        let (count, ids) = self.update(|state| {
            let ids: Vec<String> = state.peers.iter().map(|p| p.id.clone()).collect();
            state.peers.clear();
            state.forget_orphans();
            (ids.len(), ids)
        })?;
        self.reconcile_ledger();
        self.close_sockets(|_| true);
        self.forget_peers(&ids);
        Ok(count)
    }

    fn close_sockets(&self, which: impl Fn(&str) -> bool) {
        self.live.lock().unwrap().retain(|(id, notify)| {
            let close = which(id);
            if close {
                notify.notify_one();
            }
            !close
        });
    }

    /// The paired peer a token belongs to, and a fresh signal that closes this
    /// connection when the peer is revoked. Refreshes the peer's idle clock.
    fn identify(&self, token: &str) -> Option<(String, Arc<Notify>)> {
        let now = now_ms();
        let wanted = hash(token);
        let state = self.state_or_deny_all();
        let peer = state.peers.iter().find(|p| p.token_hash == wanted && !p.expired(now))?;
        self.touch(&peer.id, peer.last_used_ms);
        let notify = Arc::new(Notify::new());
        self.live.lock().unwrap().push((peer.id.clone(), notify.clone()));
        Some((peer.id.clone(), notify))
    }

    /// Refresh a peer's idle clock, at most once per [`TOUCH_INTERVAL_MS`].
    fn touch(&self, id: &str, last_used_ms: i64) {
        let now = now_ms();
        if now - last_used_ms < TOUCH_INTERVAL_MS {
            return;
        }
        let _ = self.update(|state| {
            if let Some(peer) = state.peers.iter_mut().find(|p| p.id == id) {
                peer.last_used_ms = now;
            }
        });
    }

    /// What `peer_id` may reach, or `None` when it is no longer paired. Reused
    /// for a second, so filtering a busy stream does not read the file per item.
    pub fn access(&self, peer_id: &str) -> Option<PeerAccess> {
        let now = Instant::now();
        if let Some((at, access)) = self.access.lock().unwrap().get(peer_id)
            && now.duration_since(*at) < ACCESS_CACHE
        {
            return Some(access.clone());
        }
        let state = self.state_or_deny_all();
        let ms = now_ms();
        let Some(peer) = state.peers.iter().find(|p| p.id == peer_id && !p.expired(ms)) else {
            self.access.lock().unwrap().remove(peer_id);
            return None;
        };
        let chats: HashSet<String> = state.chats.iter().filter(|c| c.peer_id == peer_id).map(|c| c.chat_id.clone()).collect();
        let access = PeerAccess { max_posture: peer.max_posture, scope: peer.scope, chats: Arc::new(chats) };
        self.access.lock().unwrap().insert(peer_id.to_string(), (now, access.clone()));
        Some(access)
    }

    /// Record that `peer_id` created `chat_id`, and where its reports go.
    /// Idempotent for the same peer; a chat another peer created is refused.
    pub fn claim_chat(&self, peer_id: &str, chat_id: &str, remote_parent: Option<&str>) -> Result<(), String> {
        self.claim_chat_as(peer_id, chat_id, remote_parent, None, &HashSet::new())
    }

    /// [`Self::claim_chat`] for a Lead (`lead`): refused past the project's
    /// Lead limit or when its `ownedPaths` overlap another live Lead of the
    /// same peer (a Manager hand-off must not reset it). `archived` are the chats that no longer hold a slot.
    /// The count and the claim are one atomic update, so two Leads started
    /// together cannot both take the last slot.
    pub fn claim_chat_as(
        &self,
        peer_id: &str,
        chat_id: &str,
        remote_parent: Option<&str>,
        lead: Option<&PeerLeadClaim>,
        archived: &HashSet<String>,
    ) -> Result<(), String> {
        let outcome = self
            .update(|state| {
                if !state.peers.iter().any(|p| p.id == peer_id) {
                    return Err("this peer is no longer paired".to_string());
                }
                if let Some(existing) = state.chats.iter().find(|c| c.chat_id == chat_id) {
                    return if existing.peer_id == peer_id { Ok(()) } else { Err("that chat belongs to another peer".to_string()) };
                }
                if state.chats.iter().filter(|c| c.peer_id == peer_id).count() >= MAX_PEER_CHATS {
                    return Err(format!("this peer already owns {MAX_PEER_CHATS} chats; archive some and revoke old pairings"));
                }
                if let Some(lead) = lead {
                    let others: Vec<&PeerChat> = state
                        .chats
                        .iter()
                        .filter(|c| c.peer_id == peer_id && c.lead_item_id.is_some())
                        .filter(|c| !archived.contains(&c.chat_id) && c.lead_item_id.as_deref() != Some(lead.item_id.as_str()))
                        .collect();
                    crate::lead_role::check_lead_count(others.len()).map_err(|e| e.to_string())?;
                    let spec_of = |paths: &[String]| mast_proto::WorkItemTaskSpec { owned_paths: paths.to_vec(), ..Default::default() };
                    if !lead.owned_paths.is_empty() {
                        let held: Vec<_> = others
                            .iter()
                            .filter(|c| !c.lead_owned_paths.is_empty())
                            .filter_map(|c| c.lead_item_id.as_deref().map(|id| crate::lead_role::subtree_lease(id, &spec_of(&c.lead_owned_paths))))
                            .collect();
                        crate::path_leases::PathLeaseRegistry::new(held)
                            .check(&crate::lead_role::subtree_lease(&lead.item_id, &spec_of(&lead.owned_paths)))
                            .map_err(|wait| format!("Lead subtree lease: {wait}"))?;
                    }
                }
                state.chats.push(PeerChat {
                    peer_id: peer_id.to_string(),
                    chat_id: chat_id.to_string(),
                    remote_parent: remote_parent.map(str::to_string),
                    lead_item_id: lead.map(|l| l.item_id.clone()),
                    lead_owned_paths: lead.map(|l| l.owned_paths.clone()).unwrap_or_default(),
                    created_at_ms: now_ms(),
                });
                Ok(())
            })
            .map_err(|e| format!("could not record the chat: {e}"))?;
        self.access.lock().unwrap().remove(peer_id);
        outcome
    }

    /// Move a Lead's role from `from` to its hand-off successor `to`, in one
    /// update: the successor takes the Lead's item, lease and remote parent,
    /// and the predecessor keeps only the peer's access to read it. The slot
    /// and the lease are therefore held by one chat at any time, so the Lead
    /// is counted once and neither limit can be passed by a hand-off. A repeat
    /// (a retried hand-off) changes nothing and returns `false`.
    pub fn transfer_lead(&self, from: &str, to: &str) -> Result<bool, String> {
        let peer = self
            .update(|state| {
                let Some(source) = state.chats.iter().position(|c| c.chat_id == from && c.lead_item_id.is_some()) else {
                    return Ok(None);
                };
                if from == to {
                    return Ok(None);
                }
                let peer_id = state.chats[source].peer_id.clone();
                if let Some(existing) = state.chats.iter().find(|c| c.chat_id == to) {
                    // Only the same peer's chat that holds no Lead role yet.
                    if existing.peer_id != peer_id || existing.lead_item_id.is_some() {
                        return Err("the successor chat already belongs to another role".to_string());
                    }
                }
                let held = state.chats[source].clone();
                let successor = PeerChat { chat_id: to.to_string(), created_at_ms: now_ms(), ..held };
                match state.chats.iter().position(|c| c.chat_id == to) {
                    Some(at) => state.chats[at] = successor,
                    None => state.chats.push(successor),
                }
                let predecessor = &mut state.chats[source];
                predecessor.lead_item_id = None;
                predecessor.lead_owned_paths.clear();
                predecessor.remote_parent = None;
                Ok(Some(peer_id))
            })
            .map_err(|e| format!("could not record the Lead hand-off: {e}"))??;
        let moved = peer.is_some();
        if let Some(peer) = peer {
            self.access.lock().unwrap().remove(&peer);
        }
        Ok(moved)
    }

    /// The Leads `peer_id` started here that still hold a slot (`archived`
    /// are the chats that do not).
    pub fn live_leads(&self, peer_id: &str, archived: &HashSet<String>) -> Vec<wire::PeerLeadInfo> {
        self.state_or_deny_all()
            .chats
            .iter()
            .filter(|c| c.peer_id == peer_id && !archived.contains(&c.chat_id))
            .filter_map(|c| {
                Some(wire::PeerLeadInfo { chat_id: c.chat_id.clone(), lead_item_id: c.lead_item_id.clone()?, parent_chat_id: c.remote_parent.clone() })
            })
            .collect()
    }

    /// The peer that created `chat_id` and the parent it named, if it named one.
    fn remote_parent(&self, chat_id: &str) -> Option<(String, String)> {
        let state = self.state_or_deny_all();
        let chat = state.chats.iter().find(|c| c.chat_id == chat_id)?;
        if !state.peers.iter().any(|p| p.id == chat.peer_id) {
            return None;
        }
        Some((chat.peer_id.clone(), chat.remote_parent.clone()?))
    }

    /// Queue a report from `chat_id`. The same text from the same chat within
    /// 45 seconds of the first is a retry (a lost reply) and queues nothing
    /// more, even when the first was already collected. The window starts at
    /// the first report, so a retry never lands in a "next" bucket.
    fn enqueue_report(&self, chat_id: &str, title: Option<&str>, text: &str) -> Result<Option<(String, String)>, String> {
        self.enqueue_report_at(chat_id, title, text, now_ms())
    }

    fn enqueue_report_at(&self, chat_id: &str, title: Option<&str>, text: &str, now: i64) -> Result<Option<(String, String)>, String> {
        let digest = hash(text);
        self.update(|state| {
            let Some(chat) = state.chats.iter().find(|c| c.chat_id == chat_id).cloned() else {
                return Ok(None);
            };
            let Some(parent) = chat.remote_parent.clone() else {
                return Ok(None);
            };
            if !state.peers.iter().any(|p| p.id == chat.peer_id) {
                return Ok(None);
            }
            state.recent.retain(|r| (now - r.at_ms).abs() < REPORT_DEDUPE_MS);
            if state.recent.iter().any(|r| r.chat_id == chat_id && r.digest == digest) {
                return Ok(Some((chat.peer_id, parent)));
            }
            if state.reports.iter().filter(|r| r.peer_id == chat.peer_id).count() >= MAX_PENDING_REPORTS {
                return Err(format!("{MAX_PENDING_REPORTS} reports are waiting for the peer to collect them; is it connected?"));
            }
            let id = mast_proto::derive_id(&format!("{chat_id}\n{now}\n{digest}"), "peer-report");
            state.reports.push(StoredReport {
                peer_id: chat.peer_id.clone(),
                item: wire::PeerReportItem {
                    id,
                    chat_id: chat_id.to_string(),
                    title: title.map(str::to_string),
                    parent_chat_id: parent.clone(),
                    text: text.to_string(),
                    created_at_ms: now,
                    lead_item_id: chat.lead_item_id.clone(),
                },
            });
            state.recent.push(RecentReport { chat_id: chat_id.to_string(), digest, at_ms: now });
            if state.recent.len() > MAX_RECENT_REPORTS {
                let excess = state.recent.len() - MAX_RECENT_REPORTS;
                state.recent.drain(..excess);
            }
            Ok(Some((chat.peer_id, parent)))
        })
        .map_err(|e| format!("could not queue the report: {e}"))?
    }

    /// The oldest undelivered reports for a peer, after passing over `skip`.
    pub fn pending_reports(&self, peer_id: &str, skip: usize, limit: usize) -> Vec<wire::PeerReportItem> {
        self.state_or_deny_all()
            .reports
            .into_iter()
            .filter(|r| r.peer_id == peer_id)
            .skip(skip)
            .take(limit)
            .map(|r| r.item)
            .collect()
    }

    /// Forget reports the peer confirmed. Unknown ids are ignored, so a repeated ack is fine.
    pub fn ack_reports(&self, peer_id: &str, ids: &[String]) -> std::io::Result<usize> {
        self.update(|state| {
            let before = state.reports.len();
            state.reports.retain(|r| !(r.peer_id == peer_id && ids.contains(&r.item.id)));
            before - state.reports.len()
        })
    }

    /// The distinct parent chats on the peer's device that its workers named, newest first.
    pub fn remote_parents(&self, peer_id: &str) -> Vec<String> {
        let mut parents: Vec<String> = Vec::new();
        for chat in self.state_or_deny_all().chats.iter().rev().filter(|c| c.peer_id == peer_id) {
            if let Some(parent) = &chat.remote_parent
                && !parents.contains(parent) && parents.len() < 50 {
                parents.push(parent.clone());
            }
        }
        parents
    }

    /// How many chats a peer created and how many reports wait for it.
    pub fn peer_counts(&self, peer_id: &str) -> (usize, usize) {
        let state = self.state_or_deny_all();
        (
            state.chats.iter().filter(|c| c.peer_id == peer_id).count(),
            state.reports.iter().filter(|r| r.peer_id == peer_id).count(),
        )
    }

    /// The handshake decision for the peer listener. `service` is the engine's
    /// full service; paired peers only ever see it through [`PeerGate`].
    pub fn authenticator(self: &Arc<Self>, service: Arc<dyn RpcService>) -> PeerAuthenticator {
        let registry = self.clone();
        Arc::new(move |bearer: Option<&str>, tag: Option<&str>| {
            let bearer = bearer?;
            if let Some(code) = bearer.strip_prefix(PAIRING_PREFIX) {
                // Only while a window is open, and then for one thing: redeeming this code.
                if !registry.pairing_open() {
                    return None;
                }
                // A pairing socket lives for one redeem attempt, or 30 seconds,
                // so strangers cannot hold the connection slots.
                let close = Arc::new(Notify::new());
                close_after(close.clone(), PAIRING_SOCKET_LIFETIME);
                let pairing = Arc::new(PairService { registry: registry.clone(), code: code.to_string(), close: close.clone() });
                return Some(PeerSession { service: pairing, revoked: close });
            }
            let Some((id, revoked)) = registry.identify(bearer) else {
                // A revoked pairing may still read what became of its calls, but only
                // through the engine's ask tag: any other dial is a plain 401.
                if tag != Some(CLIENT_ENGINE_ASK) {
                    return None;
                }
                let ledger = registry.ledger()?;
                let (id, _) = ledger.find_ended(&hash(bearer))?;
                let service = Arc::new(EndedPairing { ledger, peer_id: id, token_hash: hash(bearer) });
                return Some(PeerSession { service, revoked: Arc::new(Notify::new()) });
            };
            let gate = PeerGate {
                inner: service.clone(),
                local_device: OnceCell::new(),
                peer: Some((registry.clone(), id)),
                last_touch: Mutex::new(now_ms()),
                client: PeerClient::from_tag(tag),
            };
            Some(PeerSession { service: Arc::new(gate), revoked })
        })
    }
}

impl RemoteReportSink for PeerRegistry {
    fn remote_parent_of(&self, chat_id: &str) -> Option<(String, String)> {
        self.remote_parent(chat_id)
    }

    fn report(&self, chat_id: &str, title: Option<&str>, text: &str) -> Option<Result<mast_proto::ReportToParentResult, String>> {
        self.report_status(chat_id, title, text, false)
    }

    fn lead_item_of(&self, chat_id: &str) -> Option<String> {
        self.state_or_deny_all().chats.iter().find(|c| c.chat_id == chat_id)?.lead_item_id.clone()
    }

    fn transfer_lead(&self, from: &str, to: &str) -> Result<bool, String> {
        PeerRegistry::transfer_lead(self, from, to)
    }

    fn report_status(&self, chat_id: &str, title: Option<&str>, text: &str, done: bool) -> Option<Result<mast_proto::ReportToParentResult, String>> {
        self.remote_parent(chat_id)?;
        let (text, mut truncated) = mast_proto::cap_worker_report(text);
        if text.is_empty() {
            return Some(Err("text is empty".into()));
        }
        // A Lead's report crosses the link as its bounded digest, never whole.
        let text = match self.lead_item_of(chat_id) {
            Some(item) => {
                truncated = truncated || text.len() > mast_proto::MAX_LEAD_DIGEST_TOKENS as usize * 4;
                crate::lead_role::digest_for_manager_status(&item, chat_id, &text, done)
            }
            None => text,
        };
        match self.enqueue_report(chat_id, title, &text) {
            Ok(Some((_, parent))) => Some(Ok(mast_proto::ReportToParentResult {
                parent_chat_id: parent,
                delivery: "queuedForRemoteParent".into(),
                held_reason: None,
                next_delivery_at_ms: None,
                truncated,
            })),
            Ok(None) => None,
            Err(message) => Some(Err(message)),
        }
    }
}

/// Git jobs (applying or making a bundle) running at once for all peers, so one
/// peer cannot hold every blocking thread of the engine.
static GIT_JOBS: tokio::sync::Semaphore = tokio::sync::Semaphore::const_new(2);

/// Create `path` readable by its owner only, from the first byte.
pub(crate) fn write_private(path: &Path, bytes: &[u8]) -> std::io::Result<()> {
    use std::io::Write;
    let mut options = std::fs::OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    let mut file = options.open(path)?;
    file.write_all(bytes)?;
    // The outbox and ownership records must survive power loss, not just a crash.
    file.sync_all()
}

/// How long a pairing socket may stay open without redeeming.
const PAIRING_SOCKET_LIFETIME: std::time::Duration = std::time::Duration::from_secs(30);
/// How long a pairing socket stays open after a redeem attempt, so the reply is delivered.
const PAIRING_REPLY_GRACE: std::time::Duration = std::time::Duration::from_secs(1);

/// Signal `notify` after `delay`.
fn close_after(notify: Arc<Notify>, delay: std::time::Duration) {
    tokio::spawn(async move {
        tokio::time::sleep(delay).await;
        notify.notify_one();
    });
}

/// What a revoking or revoked pairing's token may still do: ask what became of
/// its calls and forget answered ones. It reaches nothing else.
struct EndedPairing {
    ledger: Arc<crate::peer_ledger::PeerLedger>,
    peer_id: String,
    token_hash: String,
}

#[async_trait]
impl RpcService for EndedPairing {
    async fn handle(&self, method: &str, params: serde_json::Value) -> Result<RpcReply, RpcError> {
        let key = |params: serde_json::Value| {
            serde_json::from_value::<wire::PeerCallKeyParams>(params).map(|p| p.key).map_err(|e| RpcError::Failed(format!("bad {method} params: {e}")))
        };
        match method {
            wire::PEER_CALL_OUTCOME => {
                let reply = self.ledger.outcome(&self.peer_id, &self.token_hash, false, &key(params)?).map_err(RpcError::Failed)?;
                Ok(RpcReply::Value(serde_json::to_value(reply).map_err(|e| RpcError::Failed(e.to_string()))?))
            }
            wire::PEER_CALL_ACK => {
                let removed = self.ledger.ack(&self.peer_id, &key(params)?);
                Ok(RpcReply::Value(serde_json::json!({ "removed": removed })))
            }
            other => Err(RpcError::Failed(match self.ledger.pairing_state(&self.peer_id) {
                Some(crate::peer_ledger::PairingState::Revoking) => format!("pairing-revoking: {other} is refused; this pairing is being revoked"),
                _ => format!("pairing-revoked: {other} is refused; this pairing is revoked"),
            })),
        }
    }
}

/// Whether any object in `value` has a `targetDeviceId` field.
fn names_a_target_device(value: &serde_json::Value) -> bool {
    match value {
        serde_json::Value::Object(map) => map.contains_key("targetDeviceId") || map.values().any(names_a_target_device),
        serde_json::Value::Array(items) => items.iter().any(names_a_target_device),
        _ => false,
    }
}

/// Serves only [`PEER_PAIR_METHOD`], for a caller that presented a pairing code.
struct PairService {
    registry: Arc<PeerRegistry>,
    code: String,
    close: Arc<Notify>,
}

#[async_trait]
impl RpcService for PairService {
    async fn handle(&self, method: &str, params: serde_json::Value) -> Result<RpcReply, RpcError> {
        if method != PEER_PAIR_METHOD {
            return Err(RpcError::Failed(format!("{method} needs a paired device")));
        }
        let label = params.get("label").and_then(|v| v.as_str()).unwrap_or("peer").to_string();
        let registry = self.registry.clone();
        let code = self.code.clone();
        let outcome = tokio::task::spawn_blocking(move || registry.redeem(&code, &label)).await;
        // One attempt per socket, successful or not.
        close_after(self.close.clone(), PAIRING_REPLY_GRACE);
        let token = outcome.map_err(|e| RpcError::Failed(e.to_string()))?.map_err(RpcError::Failed)?;
        RpcReply::value(&serde_json::json!({ "token": token }))
    }
}

/// The service a paired peer reaches: [`PEER_METHODS`] only, with `Mutate` and
/// `QueueCommand` narrowed to the operations the MCP server sends, no device
/// routing, and chats hosted on this device only. A peer whose scope is `own`
/// also sees and drives only the chats it created.
pub struct PeerGate {
    inner: Arc<dyn RpcService>,
    local_device: OnceCell<String>,
    peer: Option<(Arc<PeerRegistry>, String)>,
    last_touch: Mutex<i64>,
    /// What this connection declared at the handshake.
    client: PeerClient,
}

/// What the gate knows about the caller's reach for one call.
enum Reach {
    /// A gate with no registry (tests, in-process embedding): no chat scoping.
    Unscoped,
    Peer(PeerAccess),
}

impl Reach {
    fn allows(&self, chat_id: &str) -> bool {
        match self {
            Reach::Unscoped => true,
            Reach::Peer(access) => access.allows(chat_id),
        }
    }

    fn created(&self, chat_id: &str) -> bool {
        matches!(self, Reach::Peer(access) if access.created(chat_id))
    }

    fn own_only(&self) -> bool {
        matches!(self, Reach::Peer(access) if access.scope() == PeerScope::Own)
    }
}

/// A vetted `PeerLeadCreate` is forwarded as a plain `createChat`.
fn params_into_mutate(params: &serde_json::Value) -> Result<(), RpcError> {
    if params.get("op").and_then(|v| v.as_str()) == Some("createChat") {
        Ok(())
    } else {
        Err(RpcError::Failed("PeerLeadCreate was not vetted".to_string()))
    }
}

/// Methods the gate answers itself rather than forwarding to the engine.
fn is_peer_only(method: &str) -> bool {
    matches!(
        method,
        PEER_PREFLIGHT | wire::PEER_GIT_PUT | wire::PEER_GIT_APPLY | wire::PEER_GIT_BUNDLE | wire::PEER_GIT_READ | wire::PEER_REPORTS | wire::PEER_REPORTS_ACK | wire::PEER_COMMAND_STATUS | wire::PEER_LEAD_CREATE | wire::PEER_LEADS
    )
}

const NOT_YOURS: &str = "that chat was not created by this paired peer";

impl PeerGate {
    #[allow(clippy::new_ret_no_self)] // returns the gate already wrapped as the RpcService it decorates
    pub fn new(inner: Arc<dyn RpcService>) -> Arc<dyn RpcService> {
        Arc::new(Self { inner, local_device: OnceCell::new(), peer: None, last_touch: Mutex::new(0), client: PeerClient::EngineLink })
    }

    /// A gate for the same caller that a detached keyed call runs its write through.
    fn fork(&self) -> PeerGate {
        PeerGate {
            inner: self.inner.clone(),
            local_device: OnceCell::new(),
            peer: self.peer.clone(),
            last_touch: Mutex::new(now_ms()),
            client: self.client,
        }
    }

    /// `PeerKeyedCall`, `PeerCallOutcome` and `PeerCallAck`: the ledger decides,
    /// then a keyed write runs on a task of its own, so closing this connection
    /// (a revocation, a dropped link) never leaves its key `running` while the
    /// write is still executing.
    async fn keyed(&self, method: &str, params: serde_json::Value) -> Result<RpcReply, RpcError> {
        let failed = |message: String| RpcError::Failed(message);
        let Some((registry, peer_id)) = self.peer.as_ref() else {
            return Err(failed(format!("{method} needs a paired peer")));
        };
        let Some(ledger) = registry.ledger() else {
            return Err(failed(format!("{method} is not available: this engine keeps no peer ledger")));
        };
        let now = now_ms();
        let paired = registry.list().into_iter().find(|p| &p.id == peer_id && !p.expired(now));
        let paired_now = paired.is_some();
        let token_hash = paired.map(|p| p.token_hash).unwrap_or_default();
        let value = |value: serde_json::Value| -> Result<RpcReply, RpcError> { Ok(RpcReply::Value(value)) };
        match method {
            wire::PEER_CALL_OUTCOME => {
                let key: wire::PeerCallKeyParams = serde_json::from_value(params).map_err(|e| failed(format!("bad {method} params: {e}")))?;
                let reply = ledger.outcome(peer_id, &token_hash, paired_now, &key.key).map_err(failed)?;
                value(serde_json::to_value(reply).map_err(|e| failed(e.to_string()))?)
            }
            wire::PEER_CALL_ACK => {
                let key: wire::PeerCallKeyParams = serde_json::from_value(params).map_err(|e| failed(format!("bad {method} params: {e}")))?;
                value(serde_json::json!({ "removed": ledger.ack(peer_id, &key.key) }))
            }
            _ => {
                let call: wire::PeerKeyedCallParams = serde_json::from_value(params).map_err(|e| failed(format!("bad {method} params: {e}")))?;
                if call.key.is_empty() || call.key.len() > 128 {
                    return Err(failed("a keyed call needs a key of 1 to 128 characters".into()));
                }
                if !wire::PEER_KEYED_METHODS.contains(&call.method.as_str()) {
                    return Err(failed(format!("{} cannot be sent as a keyed call", call.method)));
                }
                if names_a_target_device(&call.params) {
                    return Err(failed("a keyed call acts on this device only: it may not carry targetDeviceId".into()));
                }
                match ledger.admit(peer_id, &token_hash, paired_now, &call.key) {
                    crate::peer_ledger::Admit::Refused(message) => Err(failed(message)),
                    crate::peer_ledger::Admit::Replay(Ok(reply)) => value(reply),
                    crate::peer_ledger::Admit::Replay(Err(message)) => Err(failed(message)),
                    crate::peer_ledger::Admit::Run => {
                        let gate = self.fork();
                        let (peer_id, key) = (peer_id.clone(), call.key.clone());
                        let task = tokio::spawn(async move {
                            if let Some(hook) = ledger.hook() {
                                hook(key.clone(), call.method.clone()).await;
                            }
                            let result = match gate.handle(&call.method, call.params).await {
                                Ok(RpcReply::Value(reply)) => Ok(reply),
                                Ok(RpcReply::Stream(_)) => Err(format!("{} answered a stream", call.method)),
                                Err(err) => Err(err.to_string()),
                            };
                            ledger.complete(&peer_id, &key, result.clone());
                            result
                        });
                        match task.await {
                            Ok(Ok(reply)) => value(reply),
                            Ok(Err(message)) => Err(failed(message)),
                            Err(err) => Err(failed(format!("the keyed call's task failed: {err}"))),
                        }
                    }
                }
            }
        }
    }

    async fn local_device_id(&self) -> Option<&str> {
        // A failed lookup is not cached: the next call retries it.
        self.local_device
            .get_or_try_init(|| async {
                match self.inner.handle(methods::LOCAL_DEVICE, serde_json::json!({})).await {
                    Ok(RpcReply::Value(value)) => value.get("deviceId").and_then(|v| v.as_str()).map(str::to_owned).ok_or(()),
                    _ => Err(()),
                }
            })
            .await
            .ok()
            .map(String::as_str)
    }

    /// The current value of one of the engine's watches.
    async fn first_item(&self, method: &str) -> Option<serde_json::Value> {
        self.first_item_with(method, serde_json::json!({})).await
    }

    async fn first_item_with(&self, method: &str, params: serde_json::Value) -> Option<serde_json::Value> {
        match self.inner.handle(method, params).await {
            Ok(RpcReply::Stream(mut stream)) => stream.next().await,
            _ => None,
        }
    }

    /// Pending input questions for `(chat_id, request_id)` from the live session
    /// snapshot first, falling back to unresolved input parts in the transcript.
    async fn pending_input_questions(&self, chat_id: &str, request_id: &str) -> Option<Vec<mast_proto::UserInputQuestion>> {
        if let Some(sessions) = self.first_item(methods::WATCH_SESSIONS).await
            && let Some(rows) = sessions.as_array()
        {
            for row in rows {
                if row.get("chatId").and_then(|v| v.as_str()) != Some(chat_id) {
                    continue;
                }
                let Some(awaiting) = row.get("awaitingInput").filter(|v| !v.is_null()) else {
                    continue;
                };
                if let Ok(input) = serde_json::from_value::<mast_proto::AwaitingInput>(awaiting.clone())
                    && input.request_id == request_id
                {
                    return Some(input.questions);
                }
            }
        }
        let frame = self
            .first_item_with(methods::WATCH_DOC_MESSAGES, serde_json::json!({ "chatId": chat_id }))
            .await?;
        let mast_doc::TranscriptFrame::Reset { reset } = serde_json::from_value(frame).ok()? else {
            return None;
        };
        reset.iter().rev().find_map(|entry| {
            entry.parts.iter().rev().find_map(|part| match part {
                mast_doc::MessagePart::Input { request_id: id, questions, resolved: false, .. }
                    if id == request_id =>
                {
                    Some(questions.clone())
                }
                _ => None,
            })
        })
    }

    /// Whether a chat with this id exists. An unreadable list is an error, never "no".
    async fn chat_exists(&self, chat_id: &str) -> Result<bool, String> {
        self.first_item(methods::WATCH_CHATS)
            .await
            .and_then(|value| value.as_array().map(|rows| rows.iter().any(|row| row.get("id").and_then(|v| v.as_str()) == Some(chat_id))))
            .ok_or_else(|| "could not read this device's chats".to_string())
    }

    /// Folders a worktree prune must keep: those of this device's live chats
    /// and the worktrees they bound, and of the Space's build jobs that wait
    /// for approval or a slot, or run. `None` when a list cannot be read, so
    /// nothing is pruned.
    async fn folders_in_use(&self, space_id: &str) -> Option<Vec<PathBuf>> {
        let chats = self.first_item(methods::WATCH_CHATS).await?;
        let jobs = self.first_item_with(methods::WATCH_BUILD_JOBS, serde_json::json!({ "spaceId": space_id })).await?;
        let bound = self.first_item(methods::WATCH_CHAT_DIFF_TARGETS).await?;
        let live: Vec<&serde_json::Value> =
            chats.as_array()?.iter().filter(|row| row.get("archived").and_then(|v| v.as_bool()) != Some(true)).collect();
        let live_ids: HashSet<&str> = live.iter().filter_map(|row| row.get("id").and_then(|v| v.as_str())).collect();
        let mut folders: Vec<PathBuf> = live
            .iter()
            .flat_map(|row| ["cwd", "harnessSessionCwd"].map(|key| row.get(key).and_then(|v| v.as_str()).map(PathBuf::from)))
            .flatten()
            .collect();
        folders.extend(
            bound
                .as_array()?
                .iter()
                .filter(|row| row.get("chatId").and_then(|v| v.as_str()).is_some_and(|id| live_ids.contains(id)))
                .flat_map(|row| row.get("targets").and_then(|v| v.as_array()).into_iter().flatten())
                .filter_map(|target| target.get("path").and_then(|v| v.as_str()).map(PathBuf::from)),
        );
        let waiting = |row: &&serde_json::Value| matches!(row.get("state").and_then(|v| v.as_str()), Some("awaiting_approval" | "queued" | "running"));
        folders.extend(
            jobs.get("jobs")?.as_array()?.iter().filter(waiting).filter_map(|row| row.get("cwd").and_then(|v| v.as_str()).map(PathBuf::from)),
        );
        Some(folders)
    }

    /// Chats on this device that are archived (they no longer hold a Lead slot).
    async fn archived_chat_ids(&self) -> Result<HashSet<String>, String> {
        let rows = self.first_item(methods::WATCH_CHATS).await.ok_or("could not read this device's chats")?;
        Ok(rows
            .as_array()
            .into_iter()
            .flatten()
            .filter(|row| row.get("archived").and_then(|v| v.as_bool()) == Some(true))
            .filter_map(|row| row.get("id").and_then(|v| v.as_str()).map(str::to_string))
            .collect())
    }

    /// The folder of a Space that lives on this device.
    async fn space_path(&self, space_id: &str) -> Result<PathBuf, String> {
        let spaces = self.first_item(methods::WATCH_SPACES).await.ok_or("could not read this device's Spaces")?;
        let local = self.local_device_id().await.ok_or("could not tell which device this is")?;
        let space = spaces
            .as_array()
            .and_then(|rows| rows.iter().find(|row| row.get("id").and_then(|v| v.as_str()) == Some(space_id)))
            .ok_or("no such Space on this device")?;
        if space.get("deviceId").and_then(|v| v.as_str()) != Some(local) {
            return Err("that Space is not on this device".into());
        }
        space.get("path").and_then(|v| v.as_str()).map(PathBuf::from).ok_or_else(|| "that Space has no folder".to_string())
    }

    fn reach(&self) -> Result<Reach, String> {
        match &self.peer {
            None => Ok(Reach::Unscoped),
            Some((registry, id)) => registry.access(id).map(Reach::Peer).ok_or_else(|| "this peer is no longer paired".to_string()),
        }
    }

    /// Why a call is refused, or the params to forward (a peer's `parentChatId`
    /// is removed: it names a chat on the peer's device, never one here).
    async fn vet(&self, method: &str, mut params: serde_json::Value) -> Result<serde_json::Value, String> {
        if !PEER_METHODS.contains(&method) {
            return Err(format!("{method} is not available to a paired peer"));
        }
        if params.get("targetDeviceId").is_some_and(|v| !v.is_null()) {
            return Err("a paired peer cannot route a call to another device".to_string());
        }
        let reach = self.reach()?;
        let chat_param = |params: &serde_json::Value| params.get("chatId").and_then(|v| v.as_str()).unwrap_or_default().to_string();
        if method == wire::PEER_LEAD_CREATE {
            // The Manager's engine, having admitted the Lead against its whole
            // project, asks for a createChat that names a Lead. It is vetted
            // as a createChat with the Lead fields allowed.
            if let Some(device) = params.get("deviceId").and_then(|v| v.as_str())
                && self.local_device_id().await != Some(device)
            {
                return Err("a paired peer can only create chats on this device".to_string());
            }
            if params.get("leadItemId").and_then(|v| v.as_str()).is_none_or(|i| i.trim().is_empty()) {
                return Err("PeerLeadCreate needs leadItemId".to_string());
            }
            params["op"] = serde_json::Value::String("createChat".into());
            self.vet_create_chat(&reach, &mut params, true).await?;
        }
        if method == methods::MUTATE {
            let op = params.get("op").and_then(|v| v.as_str()).unwrap_or_default().to_string();
            if !PEER_MUTATE_OPS.contains(&op.as_str()) {
                return Err(format!("Mutate {op:?} is not available to a paired peer"));
            }
            // A chat created here must be hosted here, not on another device of this account.
            if let Some(device) = params.get("deviceId").and_then(|v| v.as_str())
                && self.local_device_id().await != Some(device)
            {
                return Err("a paired peer can only create chats on this device".to_string());
            }
            match op.as_str() {
                "createChat" => self.vet_create_chat(&reach, &mut params, false).await?,
                _ if !reach.allows(&chat_param(&params)) => return Err(NOT_YOURS.to_string()),
                _ => {}
            }
        }
        if method == methods::QUEUE_COMMAND {
            let kind = params.pointer("/command/kind").and_then(|v| v.as_str()).unwrap_or_default();
            if !PEER_COMMAND_KINDS.contains(&kind) {
                return Err(format!("QueueCommand {kind:?} is not available to a paired peer"));
            }
            if matches!(kind, "run" | "autoMessage") && let Reach::Peer(access) = &reach {
                self.vet_run_request(access, &mut params).await?;
            }
        }
        if matches!(method, methods::QUEUE_COMMAND | methods::QUEUE_MESSAGE | methods::WATCH_DOC_MESSAGES) && !reach.allows(&chat_param(&params)) {
            return Err(NOT_YOURS.to_string());
        }
        if method == methods::QUEUE_COMMAND
            && let Reach::Peer(access) = &reach
            && matches!(
                params.pointer("/command/kind").and_then(|v| v.as_str()),
                Some("respondInput" | "respondLiveInput")
            )
        {
            self.vet_respond_input(access, &chat_param(&params), &params).await?;
        }
        Ok(params)
    }

    async fn vet_respond_input(&self, access: &PeerAccess, chat_id: &str, params: &serde_json::Value) -> Result<(), String> {
        if access.max_posture != PeerPostureCeiling::Ask {
            return Ok(());
        }
        let ceiling_err = || "approving an input request exceeds the paired peer's posture ceiling".to_string();
        let command: mast_doc::SessionCommandPayload = serde_json::from_value(params["command"].clone())
            .map_err(|_| ceiling_err())?;
        let (request_id, answers) = match command {
            mast_doc::SessionCommandPayload::RespondInput { request_id, answers, .. }
            | mast_doc::SessionCommandPayload::RespondLiveInput { request_id, answers } => (request_id, answers),
            _ => return Err(ceiling_err()),
        };
        if request_id.trim().is_empty() || answers.is_empty() {
            return Err(ceiling_err());
        }
        let questions = self
            .pending_input_questions(chat_id, &request_id)
            .await
            .filter(|questions| !questions.is_empty())
            .ok_or_else(ceiling_err)?;
        for answer in &answers {
            let question = if questions.len() == 1 && answers.len() == 1 {
                &questions[0]
            } else {
                questions
                    .iter()
                    .find(|question| question.id == answer.question_id)
                    .ok_or_else(ceiling_err)?
            };
            if is_approval_question(question) && !is_decline_answer_for_question(question, answer) {
                return Err(ceiling_err());
            }
        }
        Ok(())
    }

    /// `lead_ok` is true only for [`wire::PEER_LEAD_CREATE`]. The bare
    /// `createChat` any holder of the peer's token can send never starts a
    /// Lead: the Manager's engine admits a Lead (limits across the whole
    /// project) before it asks for one here.
    async fn vet_create_chat(&self, reach: &Reach, params: &mut serde_json::Value, lead_ok: bool) -> Result<(), String> {
        if !lead_ok && ["leadItemId", "leadOwnedPaths"].iter().any(|key| params.get(*key).is_some_and(|v| !v.is_null())) {
            return Err("a Lead is started by the Manager's engine (launch it through your own Mast: create_chat with standingRole lead and peer), not by a direct createChat".to_string());
        }
        if let Reach::Peer(access) = reach {
            access.max_posture.vet(params)?;
            access.max_posture.vet(&params["config"])?;
        }
        let chat_id = params
            .get("chatId")
            .and_then(|v| v.as_str())
            .map(str::trim)
            .filter(|id| !id.is_empty())
            .ok_or("createChat needs a chatId")?
            .to_string();
        params["chatId"] = serde_json::Value::String(chat_id.clone());
        if reach.own_only() {
            if params.get("spaceId").and_then(|v| v.as_str()).is_none_or(|s| s.trim().is_empty()) {
                return Err("a paired peer can only create chats in a Space".to_string());
            }
            self.vet_create_location(params).await?;
            for key in ["sideOf", "followupOf"] {
                if let Some(other) = params.get(key).and_then(|v| v.as_str())
                    && !reach.allows(other)
                {
                    return Err(NOT_YOURS.to_string());
                }
            }
        }
        // These engine operations derive their configuration locally and
        // ignore the submitted config (side chats even enable Auto).
        if let Reach::Peer(access) = reach
            && access.max_posture != PeerPostureCeiling::Auto
            && ["sideOf", "followupOf"].iter().any(|key| params[*key].as_str().is_some_and(|id| !id.trim().is_empty()))
        {
            return Err("derived chats require an Auto peer posture ceiling".into());
        }
        // An existing chat this peer did not create is never claimed. A peer
        // with a narrow scope may not even recreate it.
        let owned = reach.created(&chat_id);
        let may_claim = owned || !self.chat_exists(&chat_id).await?;
        if !may_claim && reach.own_only() {
            return Err("that chat id is already in use".to_string());
        }
        let remote_parent = params.as_object_mut().and_then(|o| o.remove("parentChatId")).and_then(|v| v.as_str().map(|s| s.trim().to_string())).filter(|p| !p.is_empty());
        if remote_parent.as_ref().is_some_and(|p| p.len() > 100) {
            return Err("parentChatId is too long".to_string());
        }
        // A Lead the peer's Manager starts here: the opaque id of its item and
        // the paths its lease covers. Taken out so they never reach the chat row.
        let lead_item = params.as_object_mut().and_then(|o| o.remove("leadItemId")).and_then(|v| v.as_str().map(|s| s.trim().to_string())).filter(|v| !v.is_empty());
        let lead_paths: Vec<String> = params
            .as_object_mut()
            .and_then(|o| o.remove("leadOwnedPaths"))
            .and_then(|v| serde_json::from_value(v).ok())
            .unwrap_or_default();
        let lead = match lead_item {
            Some(item_id) => {
                if item_id.len() > 100 || lead_paths.len() > 64 || lead_paths.iter().any(|p| p.len() > 300) {
                    return Err("leadItemId or leadOwnedPaths is too long".to_string());
                }
                if remote_parent.is_none() {
                    return Err(crate::lead_role::LeadRefusal::LeadNeedsManager.to_string());
                }
                // A Lead with no config is refused rather than given a partial
                // one. Its runs are read-only at dispatch; the config is the
                // cap for its Workers.
                if !params.get("config").is_some_and(serde_json::Value::is_object) {
                    return Err("a Lead needs a config".to_string());
                }
                Some(PeerLeadClaim { item_id, owned_paths: lead_paths })
            }
            None => None,
        };
        if may_claim && let Some((registry, peer_id)) = &self.peer {
            let archived = if lead.is_some() { self.archived_chat_ids().await? } else { HashSet::new() };
            let (registry, peer_id, chat_id) = (registry.clone(), peer_id.clone(), chat_id);
            tokio::task::spawn_blocking(move || registry.claim_chat_as(&peer_id, &chat_id, remote_parent.as_deref(), lead.as_ref(), &archived))
                .await
                .map_err(|e| e.to_string())??;
        }
        Ok(())
    }

    /// A run request from a peer limited to its own work carries a folder, and could carry
    /// a worktree to create or files to attach: none of those may point outside what that
    /// peer was given. The folder is replaced by its resolved path.
    async fn vet_run_request(&self, access: &PeerAccess, params: &mut serde_json::Value) -> Result<(), String> {
        let Some((_, peer_id)) = self.peer.clone() else { return Ok(()) };
        access.max_posture.vet(&params["command"]["request"])?;
        if access.scope == PeerScope::All {
            return Ok(());
        }
        let Some(request) = params.pointer_mut("/command/request").and_then(|r| r.as_object_mut()) else {
            return Err("a run needs a request".to_string());
        };
        if request.get("worktree").is_some_and(|w| !w.is_null()) {
            return Err("a paired peer cannot ask this device to create a worktree".to_string());
        }
        if request.get("attachments").and_then(|a| a.as_array()).is_some_and(|a| !a.is_empty()) {
            return Err("a paired peer cannot attach files from this device".to_string());
        }
        let cwd = request.get("cwd").and_then(|v| v.as_str()).map(str::trim).unwrap_or_default().to_string();
        let spaces = self.first_item(methods::WATCH_SPACES).await.ok_or("could not read this device's Spaces")?;
        let local = self.local_device_id().await.ok_or("could not tell which device this is")?;
        let dirs: Vec<PathBuf> = spaces
            .as_array()
            .into_iter()
            .flatten()
            .filter(|row| row.get("deviceId").and_then(|v| v.as_str()) == Some(local))
            .filter_map(|row| row.get("path").and_then(|v| v.as_str()).map(PathBuf::from))
            .collect();
        let resolved = tokio::task::spawn_blocking(move || dirs.iter().find_map(|dir| crate::peer_git::allowed_cwd(dir, &peer_id, std::path::Path::new(&cwd))))
            .await
            .map_err(|e| e.to_string())?
            .ok_or("a paired peer can only run in a Space's folder or in a worktree it sent a branch to")?;
        request.insert("cwd".to_string(), serde_json::Value::String(resolved.to_string_lossy().to_string()));
        Ok(())
    }

    /// Where a chat limited to a peer's own work may run: the Space's folder or
    /// a worktree of a branch that peer sent, on a branch under its own namespace.
    async fn vet_create_location(&self, params: &mut serde_json::Value) -> Result<(), String> {
        let Some((_, peer_id)) = self.peer.clone() else { return Ok(()) };
        let text = |key: &str| params.get(key).and_then(|v| v.as_str()).map(str::trim).filter(|v| !v.is_empty()).map(str::to_string);
        if let Some(branch) = text("branch")
            && !branch.starts_with(&format!("peer/{}/", crate::peer_git::peer_slug(&peer_id)))
        {
            return Err("a paired peer can only start a chat on a branch it sent (push it with peer_push_branch)".to_string());
        }
        if let Some(cwd) = text("cwd") {
            let space_id = text("spaceId").unwrap_or_default();
            let space_dir = self.space_path(&space_id).await?;
            let resolved = tokio::task::spawn_blocking(move || crate::peer_git::allowed_cwd(&space_dir, &peer_id, std::path::Path::new(&cwd)))
                .await
                .map_err(|e| e.to_string())?
                .ok_or("a paired peer can only start a chat in its Space or in a worktree it sent a branch to")?;
            params["cwd"] = serde_json::Value::String(resolved.to_string_lossy().to_string());
        }
        Ok(())
    }

    fn note_activity(&self) {
        let Some((registry, id)) = &self.peer else { return };
        let now = now_ms();
        {
            let mut last = self.last_touch.lock().unwrap();
            if now - *last < TOUCH_INTERVAL_MS {
                return;
            }
            *last = now;
        }
        let (registry, id) = (registry.clone(), id.clone());
        tokio::task::spawn_blocking(move || registry.touch(&id, 0));
    }

    /// Chat rows or session rows, cut to the chats this peer may see. Applied
    /// to every peer, so a scope that changes mid-stream takes effect.
    fn scoped_stream(&self, stream: BoxStream<'static, serde_json::Value>, key: &'static str) -> BoxStream<'static, serde_json::Value> {
        let Some((registry, peer_id)) = self.peer.clone() else { return stream };
        stream
            .map(move |item| {
                let access = registry.access(&peer_id);
                match item {
                    serde_json::Value::Array(rows) => serde_json::Value::Array(
                        rows.into_iter()
                            .filter(|row| match (&access, row.get(key).and_then(|v| v.as_str())) {
                                (Some(access), Some(id)) => access.allows(id),
                                _ => false,
                            })
                            .collect(),
                    ),
                    other => other,
                }
            })
            .boxed()
    }

    /// A watch on one chat, ended as soon as the peer may no longer read that
    /// chat (its scope was narrowed). Checked on every item and once a second
    /// while the chat is quiet, so an idle watch does not outlive the change.
    fn guarded_stream(&self, stream: BoxStream<'static, serde_json::Value>, chat_id: String) -> BoxStream<'static, serde_json::Value> {
        let Some((registry, peer_id)) = self.peer.clone() else { return stream };
        let allowed = move || registry.access(&peer_id).is_some_and(|access| access.allows(&chat_id));
        let mut recheck = tokio::time::interval(WATCH_RECHECK);
        recheck.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        futures::stream::unfold((stream, recheck, allowed), |(mut stream, mut recheck, allowed)| async move {
            loop {
                tokio::select! {
                    item = stream.next() => {
                        let item = item?;
                        return allowed().then_some((item, (stream, recheck, allowed)));
                    }
                    _ = recheck.tick() => {
                        if !allowed() {
                            return None;
                        }
                    }
                }
            }
        })
        .boxed()
    }

    /// The methods only a peer calls. They need the authenticated peer's id.
    async fn peer_method(&self, method: &str, params: serde_json::Value) -> Result<RpcReply, RpcError> {
        let Some((registry, peer_id)) = self.peer.clone() else {
            return Err(RpcError::Failed(format!("{method} needs a paired device")));
        };
        let failed = RpcError::Failed;
        let root = registry.transfers_root();
        match method {
            PEER_PREFLIGHT => {
                let access = registry.access(&peer_id).ok_or_else(|| failed("peer no longer paired".into()))?;
                let target = std::env::var_os("CARGO_TARGET_DIR").map(PathBuf::from).unwrap_or_else(|| registry.data_dir.clone());
                let dir = target.ancestors().find(|p| p.is_dir()).unwrap_or(&registry.data_dir);
                #[allow(clippy::disallowed_methods)] // absolute /bin/df
                let output = tokio::process::Command::new("/bin/df").arg("-Pk").arg(dir).env("LC_ALL", "C").output().await
                    .map_err(|e| failed(format!("disk capacity unavailable: {e}")))?;
                let bytes = output.status.success().then(|| String::from_utf8_lossy(&output.stdout))
                    .and_then(|rows| rows.lines().nth(1)?.split_whitespace().nth(3)?.parse::<u64>().ok())
                    .and_then(|blocks| blocks.checked_mul(1024)).ok_or_else(|| failed("disk capacity unavailable".into()))?;
                let lock = std::env::var_os("REMOTE_CARGO_DEVICE_LOCK").map(PathBuf::from)
                    .unwrap_or_else(|| PathBuf::from("/tmp/remote-cargo-device.lock"));
                let slots = available_build_slots(&lock).map_err(|e| failed(format!("build slots unavailable: {e}")))?;
                RpcReply::value(&serde_json::json!({"freeDiskBytes": bytes, "slots": slots, "maxPosture": access.max_posture}))
            }
            wire::PEER_COMMAND_STATUS => {
                let p: wire::PeerCommandStatusParams = serde_json::from_value(params)
                    .map_err(|e| RpcError::BadParams(e.to_string()))?;
                let device_id = self.local_device_id().await.ok_or_else(|| failed("this device is unavailable".into()))?.to_owned();
                let result = tokio::task::spawn_blocking(move || {
                    if registry.remote_parent(&p.chat_id) != Some((peer_id, p.parent_chat_id)) {
                        return Err(failed("the runner is not owned by this pairing and parent chat".into()));
                    }
                    crate::agent_tools::command_run::owned_peer_command_status(&device_id, &p.chat_id, &p.idempotency_key)
                        .map_err(|e| failed(e.to_string()))
                }).await.map_err(|e| failed(e.to_string()))??;
                RpcReply::value(&result)
            }
            wire::PEER_GIT_PUT => {
                let p: wire::PeerGitPutParams = serde_json::from_value(params).map_err(|e| RpcError::BadParams(e.to_string()))?;
                let bytes = base64::engine::general_purpose::STANDARD.decode(p.data.as_bytes()).map_err(|e| RpcError::BadParams(format!("data is not base64: {e}")))?;
                let received = tokio::task::spawn_blocking(move || crate::peer_git::put_chunk(&root, &peer_id, &p.transfer_id, p.offset, &bytes))
                    .await
                    .map_err(|e| failed(e.to_string()))?
                    .map_err(failed)?;
                RpcReply::value(&wire::PeerGitPutReply { received })
            }
            wire::PEER_GIT_APPLY => {
                let p: wire::PeerGitApplyParams = serde_json::from_value(params).map_err(|e| RpcError::BadParams(e.to_string()))?;
                let repo = self.space_path(&p.space_id).await.map_err(failed)?;
                let _slot = GIT_JOBS.acquire().await.map_err(|e| failed(e.to_string()))?;
                let space_id = p.space_id.clone();
                // Bindings and build jobs still being written at this read, or
                // written after it, are rechecked right before any worktree is
                // removed (see claim_worktree_use).
                let since = std::time::Instant::now();
                let in_use = self.folders_in_use(&space_id).await;
                let mut reply = tokio::task::spawn_blocking(move || {
                    crate::peer_git::apply_bundle_since(&root, &peer_id, &repo, &p.transfer_id, &p.branch, p.size, in_use.as_deref(), since)
                })
                    .await
                    .map_err(|e| failed(e.to_string()))?
                    .map_err(failed)?;
                reply.space_id = space_id;
                RpcReply::value(&reply)
            }
            wire::PEER_GIT_BUNDLE => {
                let p: wire::PeerGitBundleParams = serde_json::from_value(params).map_err(|e| RpcError::BadParams(e.to_string()))?;
                let repo = self.space_path(&p.space_id).await.map_err(failed)?;
                let _slot = GIT_JOBS.acquire().await.map_err(|e| failed(e.to_string()))?;
                let reply = tokio::task::spawn_blocking(move || crate::peer_git::make_bundle(&root, &peer_id, &repo, &p.branch, p.base.as_deref()))
                    .await
                    .map_err(|e| failed(e.to_string()))?
                    .map_err(failed)?;
                RpcReply::value(&reply)
            }
            wire::PEER_GIT_READ => {
                let p: wire::PeerGitReadParams = serde_json::from_value(params).map_err(|e| RpcError::BadParams(e.to_string()))?;
                let (bytes, eof) = tokio::task::spawn_blocking(move || crate::peer_git::read_chunk(&root, &peer_id, &p.transfer_id, p.offset))
                    .await
                    .map_err(|e| failed(e.to_string()))?
                    .map_err(failed)?;
                RpcReply::value(&wire::PeerGitReadReply { data: base64::engine::general_purpose::STANDARD.encode(bytes), eof })
            }
            wire::PEER_REPORTS => {
                let p: wire::PeerReportsParams = serde_json::from_value(params).unwrap_or_default();
                let (reports, parents) = tokio::task::spawn_blocking(move || {
                    (registry.pending_reports(&peer_id, p.skip, wire::PEER_REPORTS_PAGE), registry.remote_parents(&peer_id))
                })
                .await
                .map_err(|e| failed(e.to_string()))?;
                RpcReply::value(&wire::PeerReportsReply { reports, parents })
            }
            wire::PEER_LEAD_CREATE => {
                // `vet` already claimed the chat for this peer as a Lead.
                params_into_mutate(&params)?;
                self.inner.handle(methods::MUTATE, params).await
            }
            wire::PEER_LEADS => {
                let archived = self.archived_chat_ids().await.map_err(failed)?;
                let leads = tokio::task::spawn_blocking(move || registry.live_leads(&peer_id, &archived))
                    .await
                    .map_err(|e| failed(e.to_string()))?;
                RpcReply::value(&wire::PeerLeadsReply { leads })
            }
            wire::PEER_REPORTS_ACK => {
                let p: wire::PeerReportsAckParams = serde_json::from_value(params).map_err(|e| RpcError::BadParams(e.to_string()))?;
                let removed = tokio::task::spawn_blocking(move || registry.ack_reports(&peer_id, &p.ids))
                    .await
                    .map_err(|e| failed(e.to_string()))?
                    .map_err(|e| failed(e.to_string()))?;
                RpcReply::value(&serde_json::json!({ "removed": removed }))
            }
            other => Err(RpcError::UnknownMethod(other.to_string())),
        }
    }
}

#[async_trait]
impl RpcService for PeerGate {
    async fn handle(&self, method: &str, params: serde_json::Value) -> Result<RpcReply, RpcError> {
        if !self.client.may_call(method) {
            tracing::warn!(method, "refused a read-only peer connection's call");
            return Err(RpcError::Failed(route_message(method)));
        }
        if matches!(method, wire::PEER_KEYED_CALL | wire::PEER_CALL_OUTCOME | wire::PEER_CALL_ACK) {
            return self.keyed(method, params).await;
        }
        let params = match self.vet(method, params).await {
            Ok(params) => params,
            Err(reason) => {
                tracing::warn!(method, %reason, "refused a paired peer's call");
                return Err(RpcError::Failed(reason));
            }
        };
        self.note_activity();
        if is_peer_only(method) {
            return self.peer_method(method, params).await;
        }
        let watched_chat = params.get("chatId").and_then(|v| v.as_str()).unwrap_or_default().to_string();
        let reply = self.inner.handle(method, params).await?;
        Ok(match (method, reply) {
            (methods::WATCH_DOC_MESSAGES, RpcReply::Stream(stream)) => RpcReply::Stream(self.guarded_stream(stream, watched_chat)),
            (methods::WATCH_CHATS, RpcReply::Stream(stream)) => RpcReply::Stream(self.scoped_stream(stream, "id")),
            (methods::WATCH_SESSIONS, RpcReply::Stream(stream)) => RpcReply::Stream(self.scoped_stream(stream, "chatId")),
            (_, reply) => reply,
        })
    }
}

/// Where a peer listener may bind: loopback, or a tailnet address (100.64.0.0/10,
/// or `fd7a:115c:a1e0::/48`). Anything else would put the engine on a network
/// Mast does not encrypt, so it is refused. `100.64.0.0/10` is also shared
/// carrier address space; only use a tailnet address you own.
pub fn peer_listen_allowed(addr: &std::net::SocketAddr) -> bool {
    match addr.ip() {
        std::net::IpAddr::V4(ip) => ip.is_loopback() || (ip.octets()[0] == 100 && (ip.octets()[1] & 0xC0) == 64),
        std::net::IpAddr::V6(ip) => ip.is_loopback() || ip.segments()[..3] == [0xfd7a, 0x115c, 0xa1e0],
    }
}

/// Serve the peer listener on `addr` until the returned task is dropped or
/// aborted. Refuses addresses outside [`peer_listen_allowed`].
pub async fn serve_peer_link(
    addr: std::net::SocketAddr,
    registry: Arc<PeerRegistry>,
    service: Arc<dyn RpcService>,
) -> std::io::Result<tokio::task::JoinHandle<()>> {
    if !peer_listen_allowed(&addr) {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            format!("{addr} is not loopback or a tailnet address; the peer link is not encrypted by Mast"),
        ));
    }
    // Settle what a previous run left `running` before any connection is accepted.
    registry.start_ledger()?;
    let listener = tokio::net::TcpListener::bind(addr).await?;
    tracing::info!(%addr, "peer link listening");
    let authenticate = registry.authenticator(service);
    Ok(tokio::spawn(async move {
        let sweeping = {
            let registry = registry.clone();
            async move {
                loop {
                    tokio::time::sleep(std::time::Duration::from_secs(2)).await;
                    let registry = registry.clone();
                    let _ = tokio::task::spawn_blocking(move || registry.sweep()).await;
                }
            }
        };
        tokio::select! {
            _ = mast_rpc::serve_ws_listener_authed(listener, authenticate) => {}
            _ = sweeping => {}
        }
    }))
}

#[cfg(test)]
mod tests {
    use super::*;

    struct Echo;

    #[async_trait]
    impl RpcService for Echo {
        async fn handle(&self, method: &str, _: serde_json::Value) -> Result<RpcReply, RpcError> {
            if method == methods::LOCAL_DEVICE {
                return RpcReply::value(&serde_json::json!({ "deviceId": "device-b" }));
            }
            if method == methods::WATCH_CHATS {
                return Ok(RpcReply::Stream(futures::stream::iter(vec![serde_json::json!([])]).boxed()));
            }
            RpcReply::value(&serde_json::json!({ "handled": method }))
        }
    }

    fn refused(reply: Result<RpcReply, RpcError>) -> String {
        reply.err().expect("refused").to_string()
    }

    fn registry() -> (tempfile::TempDir, Arc<PeerRegistry>) {
        let dir = tempfile::tempdir().unwrap();
        let registry = PeerRegistry::open(dir.path()).unwrap();
        (dir, registry)
    }

    fn pair(registry: &PeerRegistry, label: &str) -> String {
        let code = registry.open_pairing().unwrap();
        registry.redeem(&code, label).unwrap()
    }

    #[test]
    fn a_code_pairs_once_and_a_wrong_code_burns_an_attempt() {
        let (_dir, registry) = registry();
        let code = registry.open_pairing().unwrap();
        assert!(registry.redeem("nope", "x").is_err());
        let token = registry.redeem(&code, "fedora").unwrap();
        assert!(registry.identify(&token).is_some());
        assert!(registry.redeem(&code, "again").is_err(), "a code is consumed on first success");
        assert_eq!(registry.list().len(), 1);
    }

    #[test]
    fn five_wrong_codes_close_the_pairing_window() {
        let (_dir, registry) = registry();
        let code = registry.open_pairing().unwrap();
        for _ in 0..PAIRING_ATTEMPTS {
            assert!(registry.redeem("nope", "x").is_err());
        }
        assert!(!registry.pairing_open());
        assert!(registry.redeem(&code, "x").is_err());
    }

    #[test]
    fn an_expired_pairing_code_is_refused() {
        let (_dir, registry) = registry();
        let code = registry.open_pairing().unwrap();
        registry.update(|state| state.pairing.as_mut().unwrap().expires_at_ms = now_ms() - 1).unwrap();
        assert!(!registry.pairing_open());
        assert!(registry.redeem(&code, "x").unwrap_err().contains("expired"));
    }

    #[test]
    fn tokens_are_stored_hashed_and_survive_a_restart() {
        let (dir, registry) = registry();
        let token = pair(&registry, "fedora");
        let on_disk = std::fs::read_to_string(dir.path().join(STATE_FILE)).unwrap();
        assert!(!on_disk.contains(&token), "the token itself is never written");
        let reopened = PeerRegistry::open(dir.path()).unwrap();
        assert!(reopened.identify(&token).is_some());
    }

    #[test]
    fn a_revoked_token_stops_working() {
        let (_dir, registry) = registry();
        let token = pair(&registry, "fedora");
        let (id, _) = registry.identify(&token).unwrap();
        assert_eq!(registry.revoke(&id).unwrap(), 1);
        assert!(registry.identify(&token).is_none());
    }

    #[test]
    fn an_idle_or_old_token_expires_and_a_sweep_forgets_it() {
        let (_dir, registry) = registry();
        let idle = pair(&registry, "idle");
        let old = pair(&registry, "old");
        registry
            .update(|state| {
                state.peers[0].last_used_ms -= TOKEN_IDLE_MS + 1;
                state.peers[1].created_at_ms -= TOKEN_ABSOLUTE_MS + 1;
            })
            .unwrap();
        assert!(registry.identify(&idle).is_none());
        assert!(registry.identify(&old).is_none());
        registry.sweep();
        assert!(registry.list().is_empty());
    }

    #[test]
    fn a_damaged_file_means_nobody_is_paired() {
        let (dir, registry) = registry();
        let token = pair(&registry, "fedora");
        std::fs::write(dir.path().join(STATE_FILE), b"{ not json").unwrap();
        assert!(registry.identify(&token).is_none());
        assert!(registry.list().is_empty());
        assert!(PeerRegistry::open(dir.path()).is_err(), "a damaged file is loud at startup");
    }

    #[test]
    fn a_revoke_from_another_process_closes_live_sockets_on_the_next_sweep() {
        let (dir, registry) = registry();
        let token = pair(&registry, "fedora");
        let (_, notify) = registry.identify(&token).unwrap();
        // The CLI is another process: its own registry value over the same file.
        let cli = PeerRegistry::open(dir.path()).unwrap();
        assert_eq!(cli.revoke("fedora").unwrap(), 1);
        registry.sweep();
        let closed = futures::FutureExt::now_or_never(notify.notified());
        assert!(closed.is_some(), "the stored permit closes the socket even if it was not waiting yet");
    }

    #[tokio::test]
    async fn the_gate_passes_chat_methods_and_refuses_files_terminals_and_routing() {
        let gate = PeerGate::new(Arc::new(Echo));
        assert!(gate.handle(methods::WATCH_CHATS, serde_json::json!({})).await.is_ok());
        assert!(gate.handle(methods::MUTATE, serde_json::json!({"op": "createChat", "chatId": "chat-1", "deviceId": "device-b"})).await.is_ok());
        assert!(gate.handle(methods::MUTATE, serde_json::json!({"op": "setChatArchived"})).await.is_ok());
        for method in [methods::READ_WORKSPACE_FILE, methods::WRITE_WORKSPACE_FILE, methods::OPEN_TERMINAL, methods::SUBMIT_REVIEW, methods::STOP_ENGINE] {
            assert!(refused(gate.handle(method, serde_json::json!({})).await).contains("not available to a paired peer"), "{method}");
        }
        for op in ["deleteSpace", "deleteChat", "createSpace", "setChatHost", "renameDevice"] {
            assert!(refused(gate.handle(methods::MUTATE, serde_json::json!({"op": op})).await).contains("not available"), "{op}");
        }
        for kind in ["steer", "interrupt", "respondInput", "respondLiveInput", "run", "autoMessage"] {
            assert!(gate.handle(methods::QUEUE_COMMAND, serde_json::json!({"command": {"kind": kind}})).await.is_ok(), "{kind}");
        }
        assert!(refused(gate.handle(methods::QUEUE_COMMAND, serde_json::json!({"command": {"kind": "shell"}})).await).contains("not available"));
        let routed = serde_json::json!({"targetDeviceId": "device-a", "command": {"kind": "run"}});
        assert!(refused(gate.handle(methods::QUEUE_COMMAND, routed).await).contains("another device"));
        assert!(gate.handle(methods::WATCH_DOC_MESSAGES, serde_json::json!({"targetDeviceId": null})).await.is_ok());
        let elsewhere = serde_json::json!({"op": "createChat", "chatId": "chat-2", "deviceId": "device-a"});
        assert!(refused(gate.handle(methods::MUTATE, elsewhere).await).contains("this device"));
    }

    #[tokio::test]
    async fn an_unpaired_caller_gets_no_service_and_pairing_needs_an_open_window() {
        let (_dir, registry) = registry();
        let authenticate = registry.authenticator(Arc::new(Echo));
        assert!(authenticate(None, None).is_none());
        assert!(authenticate(Some("not-a-token"), None).is_none());
        assert!(authenticate(Some(&format!("{PAIRING_PREFIX}whatever")), None).is_none(), "no open window, no socket");
        let code = registry.open_pairing().unwrap();
        let session = authenticate(Some(&format!("{PAIRING_PREFIX}{code}")), None).unwrap();
        assert!(session.service.handle(methods::MUTATE, serde_json::json!({})).await.is_err());
        assert!(session.service.handle(PEER_PAIR_METHOD, serde_json::json!({"label": "mac"})).await.is_ok());
        assert_eq!(registry.list().len(), 1);
    }

    #[tokio::test]
    async fn over_a_socket_a_peer_pairs_calls_and_is_cut_off_on_revoke() {
        let (_dir, registry) = registry();
        let listener = tokio::net::TcpListener::bind(("127.0.0.1", 0)).await.unwrap();
        let url = format!("ws://127.0.0.1:{}", listener.local_addr().unwrap().port());
        tokio::spawn(mast_rpc::serve_ws_listener_authed(listener, registry.authenticator(Arc::new(Echo))));

        assert!(mast_rpc::connect_ws(&url).await.is_err(), "no token, no socket");
        assert!(mast_rpc::connect_ws_bearer(&url, Some("forged")).await.is_err());

        let code = registry.open_pairing().unwrap();
        let pairing = mast_rpc::connect_ws_bearer(&url, Some(&format!("{PAIRING_PREFIX}{code}"))).await.unwrap();
        let reply = pairing.call(PEER_PAIR_METHOD, serde_json::json!({"label": "mac"})).await.unwrap();
        let token = reply["token"].as_str().unwrap().to_string();
        tokio::time::timeout(std::time::Duration::from_secs(5), async {
            while pairing.call(PEER_PAIR_METHOD, serde_json::json!({"label": "again"})).await.is_ok() {
                tokio::time::sleep(std::time::Duration::from_millis(50)).await;
            }
        })
        .await
        .expect("a pairing socket closes after one redeem attempt");
        assert_eq!(registry.list().len(), 1);

        let client = mast_rpc::connect_ws_peer(&url, Some(&token), Some(CLIENT_ENGINE_LINK)).await.unwrap();
        assert!(client.call(methods::LIST_HARNESSES, serde_json::json!({})).await.is_ok());
        assert!(client.call(methods::READ_WORKSPACE_FILE, serde_json::json!({})).await.is_err());

        assert_eq!(registry.revoke("mac").unwrap(), 1);
        tokio::time::timeout(std::time::Duration::from_secs(5), async {
            while client.call(methods::LIST_HARNESSES, serde_json::json!({})).await.is_ok() {
                tokio::time::sleep(std::time::Duration::from_millis(50)).await;
            }
        })
        .await
        .expect("revoking closes the peer's open socket");
        assert!(mast_rpc::connect_ws_bearer(&url, Some(&token)).await.is_err());
    }

    /// An engine stand-in with a chat list that grows when a chat is created.
    struct Fake {
        calls: Mutex<Vec<(String, serde_json::Value)>>,
        chats: Mutex<Vec<String>>,
        sessions: Mutex<Vec<serde_json::Value>>,
        doc_messages: Mutex<HashMap<String, serde_json::Value>>,
    }

    impl Fake {
        fn new(chats: &[&str]) -> Arc<Self> {
            Arc::new(Self {
                calls: Mutex::new(Vec::new()),
                chats: Mutex::new(chats.iter().map(|c| c.to_string()).collect()),
                sessions: Mutex::new(Vec::new()),
                doc_messages: Mutex::new(HashMap::new()),
            })
        }

        fn rows(&self, key: &str) -> serde_json::Value {
            serde_json::Value::Array(self.chats.lock().unwrap().iter().map(|id| serde_json::json!({ key: id })).collect())
        }

        fn forwarded(&self, method: &str) -> Vec<serde_json::Value> {
            self.calls.lock().unwrap().iter().filter(|(m, _)| m == method).map(|(_, p)| p.clone()).collect()
        }
    }

    #[async_trait]
    impl RpcService for Fake {
        async fn handle(&self, method: &str, params: serde_json::Value) -> Result<RpcReply, RpcError> {
            self.calls.lock().unwrap().push((method.to_string(), params.clone()));
            match method {
                methods::LOCAL_DEVICE => RpcReply::value(&serde_json::json!({ "deviceId": "device-b" })),
                methods::WATCH_CHATS => Ok(RpcReply::Stream(futures::stream::iter(vec![self.rows("id")]).boxed())),
                methods::WATCH_SESSIONS => {
                    let rows = self.sessions.lock().unwrap().clone();
                    let value = if rows.is_empty() { self.rows("chatId") } else { serde_json::Value::Array(rows) };
                    Ok(RpcReply::Stream(futures::stream::iter(vec![value]).boxed()))
                }
                // One row, then a chat that stays quiet.
                methods::WATCH_DOC_MESSAGES => {
                    let chat_id = params.get("chatId").and_then(|v| v.as_str()).unwrap_or_default();
                    let frame = self.doc_messages.lock().unwrap().get(chat_id).cloned().unwrap_or_else(|| serde_json::json!({ "row": 1 }));
                    Ok(RpcReply::Stream(futures::stream::iter(vec![frame]).chain(futures::stream::pending()).boxed()))
                }
                methods::WATCH_SPACES => Ok(RpcReply::Stream(
                    futures::stream::iter(vec![serde_json::json!([
                        { "id": "space-1", "deviceId": "device-b", "path": "/repo" },
                        { "id": "space-far", "deviceId": "device-a", "path": "/elsewhere" }
                    ])])
                    .boxed(),
                )),
                methods::MUTATE if params["op"] == "createChat" => {
                    self.chats.lock().unwrap().push(params["chatId"].as_str().unwrap().to_string());
                    RpcReply::value(&serde_json::json!({}))
                }
                _ => RpcReply::value(&serde_json::json!({ "handled": method })),
            }
        }
    }

    #[tokio::test]
    async fn a_keyed_write_runs_once_is_answered_from_the_ledger_and_never_targets_another_device() {
        let (_dir, registry) = registry();
        registry.start_ledger().unwrap();
        let fake = Fake::new(&[]);
        let gate = paired_gate(&registry, &fake, "mac");
        let create = |key: &str, extra: serde_json::Value| {
            let mut params = create("keyed-chat", extra);
            params["op"] = "createChat".into();
            serde_json::json!({ "key": key, "method": methods::MUTATE, "params": params })
        };
        let first = gate.handle(wire::PEER_KEYED_CALL, create("k1", serde_json::json!({}))).await;
        assert!(first.is_ok(), "{:?}", first.err().map(|e| e.to_string()));
        assert!(gate.handle(wire::PEER_KEYED_CALL, create("k1", serde_json::json!({}))).await.is_ok(), "a retry is answered from the ledger");
        assert_eq!(fake.forwarded(methods::MUTATE).len(), 1, "the write ran once");

        let ask = |key: &str| serde_json::json!({ "key": key });
        let RpcReply::Value(applied) = gate.handle(wire::PEER_CALL_OUTCOME, ask("k1")).await.unwrap() else { panic!("a value") };
        assert_eq!(applied["state"], "applied");
        let RpcReply::Value(unseen) = gate.handle(wire::PEER_CALL_OUTCOME, ask("never-sent")).await.unwrap() else { panic!("a value") };
        assert_eq!(unseen["state"], "refused");
        assert!(refused(gate.handle(wire::PEER_KEYED_CALL, create("never-sent", serde_json::json!({}))).await).contains("fenced"));
        assert!(refused(gate.handle(wire::PEER_KEYED_CALL, create("k2", serde_json::json!({ "targetDeviceId": "device-c" }))).await).contains("targetDeviceId"));
        let other = serde_json::json!({ "key": "k3", "method": "WatchChats", "params": {} });
        assert!(refused(gate.handle(wire::PEER_KEYED_CALL, other).await).contains("cannot be sent as a keyed call"));
        let RpcReply::Value(ack) = gate.handle(wire::PEER_CALL_ACK, ask("k1")).await.unwrap() else { panic!("a value") };
        assert_eq!(ack["removed"], true);
    }

    async fn seen(gate: &Arc<dyn RpcService>, method: &str, key: &str) -> Vec<String> {
        let RpcReply::Stream(mut stream) = gate.handle(method, serde_json::json!({})).await.unwrap() else { panic!("a stream") };
        let rows = stream.next().await.unwrap();
        rows.as_array().unwrap().iter().map(|r| r[key].as_str().unwrap().to_string()).collect()
    }

    fn paired_gate(registry: &Arc<PeerRegistry>, fake: &Arc<Fake>, label: &str) -> Arc<dyn RpcService> {
        let token = pair(registry, label);
        let authenticate = registry.authenticator(fake.clone());
        authenticate(Some(&token), Some(CLIENT_ENGINE_LINK)).unwrap().service
    }

    fn create(chat: &str, extra: serde_json::Value) -> serde_json::Value {
        let mut params = serde_json::json!({ "op": "createChat", "chatId": chat, "spaceId": "space-1" });
        params.as_object_mut().unwrap().extend(extra.as_object().unwrap().clone());
        params
    }

    #[test]
    fn preflight_observes_the_device_build_lock() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("device.lock");
        assert_eq!(available_build_slots(&path).unwrap(), 1);
        let runner = std::fs::File::create(&path).unwrap();
        runner.lock().unwrap();
        assert_eq!(available_build_slots(&path).unwrap(), 0);
        drop(runner);
        assert_eq!(available_build_slots(&path).unwrap(), 1);
    }

    #[test]
    fn peer_ceiling_preserves_lower_postures_and_rejects_host_env_overrides() {
        let ask = serde_json::json!({"autoApprove":false, "approvalRules":false});
        let rules = serde_json::json!({"approvalRules":true});
        for ceiling in [PeerPostureCeiling::Ask, PeerPostureCeiling::Rules, PeerPostureCeiling::Auto] {
            assert!(ceiling.vet(&ask).is_ok());
            assert!(ceiling.vet(&serde_json::json!({"autoApprove": null, "approvalRules": null})).is_ok());
            assert!(ceiling.vet(&serde_json::json!({"autoApprove": "true"})).unwrap_err().contains("boolean"));
            assert!(ceiling.vet(&serde_json::json!({"autoApprove": 1})).unwrap_err().contains("boolean"));
            assert!(ceiling.vet(&serde_json::json!({"approvalRules": "true"})).unwrap_err().contains("boolean"));
            assert!(ceiling.vet(&serde_json::json!({"env":{"CARGO_TARGET_DIR":"/sender"}})).is_err());
        }
        assert!(PeerPostureCeiling::Rules.vet(&rules).is_ok());
        assert!(PeerPostureCeiling::Auto.vet(&serde_json::json!({"autoApprove":true})).is_ok());
    }

    #[tokio::test]
    async fn peer_ceiling_gates_respond_input_approvals() {
        let (_dir, registry) = registry();
        let fake = Fake::new(&["other-chat"]);
        let gate = paired_gate(&registry, &fake, "fedora");
        gate.handle(methods::MUTATE, create("w1", serde_json::json!({}))).await.unwrap();

        let approval_q = mast_proto::UserInputQuestion {
            id: "q-approve".into(),
            header: "Approve command".into(),
            question: "Run `cargo test`?".into(),
            options: vec!["Yes".into(), "No".into()],
            multi_select: false,
            allow_custom: false,
            approval_scope: Some(mast_proto::ApprovalScope::Visible),
            command_approval: Some(mast_proto::CommandApproval {
                command: serde_json::json!("cargo test"),
                cwd: Some("/repo".into()),
                reason: None,
                sandbox_permissions: None,
            }),
            permission: None,
        };
        let decline_option_approval_q = mast_proto::UserInputQuestion {
            id: "q-decline-opt".into(),
            header: "Approve tool".into(),
            question: "Allow tool?".into(),
            options: vec!["Allow".into(), "Decline".into()],
            multi_select: false,
            allow_custom: false,
            approval_scope: Some(mast_proto::ApprovalScope::Summary),
            command_approval: None,
            permission: None,
        };
        let permission_choice_q = mast_proto::UserInputQuestion {
            id: "q-perm-choice".into(),
            header: "Permission".into(),
            question: "Which mode should the file use?".into(),
            options: vec!["Read".into(), "Write".into()],
            multi_select: false,
            allow_custom: false,
            approval_scope: None,
            command_approval: None,
            permission: None,
        };
        let choice_q = mast_proto::UserInputQuestion {
            id: "q-choice".into(),
            header: "Approach".into(),
            question: "Which option?".into(),
            options: vec!["Option A".into(), "Option B".into()],
            multi_select: false,
            allow_custom: false,
            approval_scope: None,
            command_approval: None,
            permission: None,
        };

        let set_live = |request_id: &str, questions: Vec<mast_proto::UserInputQuestion>| {
            *fake.sessions.lock().unwrap() = vec![serde_json::json!({
                "chatId": "w1",
                "deviceId": "device-b",
                "status": "awaitingInput",
                "awaitingInput": { "requestId": request_id, "questions": questions },
            })];
        };
        let respond = |kind: &str, request_id: &str, answers: serde_json::Value| {
            serde_json::json!({
                "chatId": "w1",
                "command": { "kind": kind, "requestId": request_id, "answers": answers }
            })
        };

        // Ask ceiling refuses affirmative, always-allow, mismatched-id, unknown, non-option, and malformed answers.
        set_live("req-cmd", vec![approval_q.clone()]);
        for kind in ["respondInput", "respondLiveInput"] {
            let yes = respond(kind, "req-cmd", serde_json::json!([{"questionId": "q-approve", "labels": ["Yes"]}]));
            assert!(refused(gate.handle(methods::QUEUE_COMMAND, yes).await).contains("posture ceiling"), "{kind}");

            let always = respond(kind, "req-cmd", serde_json::json!([{"questionId": "q-approve", "labels": ["Always allow: Bash(cargo test)"]}]));
            assert!(refused(gate.handle(methods::QUEUE_COMMAND, always).await).contains("posture ceiling"), "{kind}");

            // Single-question mismatched/empty questionId is rewritten downstream, so it must still refuse.
            let mismatched = respond(kind, "req-cmd", serde_json::json!([{"questionId": "", "labels": ["Yes"]}]));
            assert!(refused(gate.handle(methods::QUEUE_COMMAND, mismatched).await).contains("posture ceiling"), "{kind}");

            // Non-option labels (Decline/Cancel on a Yes/No prompt, or whitespace-padded No) are unclassifiable and refused.
            for bad_decline in ["Decline", "Cancel", " No ", "No "] {
                let unclassifiable = respond(kind, "req-cmd", serde_json::json!([{"questionId": "q-approve", "labels": [bad_decline]}]));
                assert!(refused(gate.handle(methods::QUEUE_COMMAND, unclassifiable).await).contains("posture ceiling"), "{kind} {bad_decline:?}");
            }

            let unknown_req = respond(kind, "req-missing", serde_json::json!([{"questionId": "q-approve", "labels": ["Yes"]}]));
            assert!(refused(gate.handle(methods::QUEUE_COMMAND, unknown_req).await).contains("posture ceiling"), "{kind}");

            let unknown_req_no = respond(kind, "req-missing", serde_json::json!([{"questionId": "q-approve", "labels": ["No"]}]));
            assert!(refused(gate.handle(methods::QUEUE_COMMAND, unknown_req_no).await).contains("posture ceiling"), "{kind}");

            let empty_answers = respond(kind, "req-cmd", serde_json::json!([]));
            assert!(refused(gate.handle(methods::QUEUE_COMMAND, empty_answers).await).contains("posture ceiling"), "{kind}");

            let empty_labels = respond(kind, "req-cmd", serde_json::json!([{"questionId": "q-approve", "labels": []}]));
            assert!(refused(gate.handle(methods::QUEUE_COMMAND, empty_labels).await).contains("posture ceiling"), "{kind}");

            let malformed = serde_json::json!({"chatId": "w1", "command": {"kind": kind, "requestId": "req-cmd"}});
            assert!(refused(gate.handle(methods::QUEUE_COMMAND, malformed).await).contains("posture ceiling"), "{kind}");

            // Exact case-insensitive match against the question's deny option stays allowed under Ask.
            for decline in ["No", "no"] {
                let no = respond(kind, "req-cmd", serde_json::json!([{"questionId": "q-approve", "labels": [decline]}]));
                assert!(gate.handle(methods::QUEUE_COMMAND, no).await.is_ok(), "{kind} {decline}");
            }
        }
        // Interrupt stays allowed under Ask.
        assert!(gate.handle(methods::QUEUE_COMMAND, serde_json::json!({"chatId": "w1", "command": {"kind": "interrupt"}})).await.is_ok());

        // An approval whose real options include "Decline" accepts "Decline" and refuses "Allow".
        set_live("req-decline-opt", vec![decline_option_approval_q]);
        let allow_bad = respond("respondInput", "req-decline-opt", serde_json::json!([{"questionId": "q-decline-opt", "labels": ["Allow"]}]));
        assert!(refused(gate.handle(methods::QUEUE_COMMAND, allow_bad).await).contains("posture ceiling"));
        let decline_ok = respond("respondInput", "req-decline-opt", serde_json::json!([{"questionId": "q-decline-opt", "labels": ["Decline"]}]));
        assert!(gate.handle(methods::QUEUE_COMMAND, decline_ok).await.is_ok());

        // A genuine choice question whose header happens to be "Permission" (no approval metadata) is allowed under Ask.
        set_live("req-perm-choice", vec![permission_choice_q]);
        for label in ["Read", "Write"] {
            let pick = respond("respondInput", "req-perm-choice", serde_json::json!([{"questionId": "q-perm-choice", "labels": [label]}]));
            assert!(gate.handle(methods::QUEUE_COMMAND, pick).await.is_ok(), "{label}");
        }

        // Non-approval questions stay allowed under Ask (from live session and from transcript fallback).
        set_live("req-choice", vec![choice_q.clone()]);
        for kind in ["respondInput", "respondLiveInput"] {
            let pick = respond(kind, "req-choice", serde_json::json!([{"questionId": "q-choice", "labels": ["Option A"]}]));
            assert!(gate.handle(methods::QUEUE_COMMAND, pick).await.is_ok(), "{kind}");
        }
        fake.sessions.lock().unwrap().clear();
        fake.doc_messages.lock().unwrap().insert(
            "w1".into(),
            serde_json::to_value(mast_doc::TranscriptFrame::reset(&[mast_doc::SessionMessageEntry {
                id: "m1".into(),
                role: mast_doc::MessageRole::Assistant,
                parts: vec![mast_doc::MessagePart::Input {
                    id: "req-doc-choice".into(),
                    request_id: "req-doc-choice".into(),
                    questions: vec![choice_q.clone()],
                    resolved: false,
                }],
                created_at: 1,
                device_id: "device-b".into(),
                status: Some(mast_doc::MessageStatus::Complete),
                continuation_of: None,
            }]))
            .unwrap(),
        );
        let doc_pick = respond("respondInput", "req-doc-choice", serde_json::json!([{"questionId": "q-choice", "labels": ["Option B"]}]));
        assert!(gate.handle(methods::QUEUE_COMMAND, doc_pick).await.is_ok());

        // Mixed approval + non-approval prompt: declining approval while answering choice is allowed; affirming approval is refused.
        set_live("req-mixed", vec![approval_q.clone(), choice_q.clone()]);
        let mixed_ok = respond("respondInput", "req-mixed", serde_json::json!([
            {"questionId": "q-approve", "labels": ["No"]},
            {"questionId": "q-choice", "labels": ["Option A"]},
        ]));
        assert!(gate.handle(methods::QUEUE_COMMAND, mixed_ok).await.is_ok());
        let mixed_bad = respond("respondInput", "req-mixed", serde_json::json!([
            {"questionId": "q-approve", "labels": ["Yes"]},
            {"questionId": "q-choice", "labels": ["Option A"]},
        ]));
        assert!(refused(gate.handle(methods::QUEUE_COMMAND, mixed_bad).await).contains("posture ceiling"));

        // Rules and Auto ceilings allow affirmative answers (downstream checks still apply).
        set_live("req-cmd", vec![approval_q]);
        for ceiling in [PeerPostureCeiling::Rules, PeerPostureCeiling::Auto] {
            registry.set_posture("fedora", ceiling).unwrap();
            for kind in ["respondInput", "respondLiveInput"] {
                let yes = respond(kind, "req-cmd", serde_json::json!([{"questionId": "q-approve", "labels": ["Yes"]}]));
                assert!(gate.handle(methods::QUEUE_COMMAND, yes).await.is_ok(), "{ceiling:?} {kind}");
            }
        }
        // Lowering the ceiling back to Ask gates future replies immediately.
        registry.set_posture("fedora", PeerPostureCeiling::Ask).unwrap();
        let yes_after_lower = respond("respondInput", "req-cmd", serde_json::json!([{"questionId": "q-approve", "labels": ["Yes"]}]));
        assert!(refused(gate.handle(methods::QUEUE_COMMAND, yes_after_lower).await).contains("posture ceiling"));
    }

    #[tokio::test]
    async fn peer_ceiling_applies_to_create_and_run_independently_of_scope() {
        let (_dir, registry) = registry();
        let fake = Fake::new(&[]);
        let gate = paired_gate(&registry, &fake, "fedora");
        for scope in [PeerScope::Own, PeerScope::All] {
            registry.set_scope("fedora", scope).unwrap();
            for (ceiling, key) in [(PeerPostureCeiling::Ask, "approvalRules"), (PeerPostureCeiling::Ask, "autoApprove"), (PeerPostureCeiling::Rules, "autoApprove")] {
                registry.set_posture("fedora", ceiling).unwrap();
                let config = serde_json::json!({(key): true});
                let reason = refused(gate.handle(methods::MUTATE, create("w", serde_json::json!({"config":config}))).await);
                assert!(reason.contains("posture ceiling"));
                for kind in ["run", "autoMessage"] {
                    let command = serde_json::json!({"chatId":"w","command":{"kind":kind,"request":config}});
                    assert!(refused(gate.handle(methods::QUEUE_COMMAND, command).await).contains("posture ceiling"));
                }
                let RpcReply::Value(info) = gate.handle(PEER_PREFLIGHT, serde_json::json!({})).await.unwrap() else { panic!() };
                assert_eq!(info["maxPosture"], serde_json::json!(ceiling));
                assert!(info["freeDiskBytes"].is_u64());
                assert!(matches!(info["slots"].as_u64(), Some(0 | 1)));
            }
        }
        assert_eq!(registry.peer_counts(&registry.list()[0].id).0, 0);
    }

    #[tokio::test]
    async fn peer_command_status_requires_the_pairing_and_the_recorded_parent() {
        let (_dir, registry) = registry();
        let fake = Fake::new(&[]);
        let owner = paired_gate(&registry, &fake, "owner");
        let other = paired_gate(&registry, &fake, "other");
        let chat_id = uuid::Uuid::new_v4().simple().to_string();
        owner.handle(methods::MUTATE, create(&chat_id, serde_json::json!({"parentChatId": "parent"}))).await.unwrap();
        let params = |parent: &str| serde_json::json!({
            "chatId": chat_id, "parentChatId": parent, "idempotencyKey": "tests"
        });
        assert!(refused(other.handle(wire::PEER_COMMAND_STATUS, params("parent")).await).contains("not owned"));
        assert!(refused(owner.handle(wire::PEER_COMMAND_STATUS, params("wrong-parent")).await).contains("not owned"));
        assert!(refused(owner.handle(wire::PEER_COMMAND_STATUS, params("parent")).await).contains("no run was started"));
    }

    #[tokio::test]
    async fn a_peer_with_own_scope_sees_and_drives_only_the_chats_it_created() {
        let (_dir, registry) = registry();
        let fake = Fake::new(&["client-work", "other-peers-chat"]);
        let gate = paired_gate(&registry, &fake, "fedora");
        assert!(seen(&gate, methods::WATCH_CHATS, "id").await.is_empty(), "unrelated chats are invisible");
        assert!(seen(&gate, methods::WATCH_SESSIONS, "chatId").await.is_empty());
        for (method, params) in [
            (methods::QUEUE_MESSAGE, serde_json::json!({"chatId": "client-work", "text": "hi"})),
            (methods::QUEUE_COMMAND, serde_json::json!({"chatId": "client-work", "command": {"kind": "steer"}})),
            (methods::QUEUE_COMMAND, serde_json::json!({"chatId": "client-work", "command": {"kind": "respondLiveInput", "requestId": "q"}})),
            (methods::WATCH_DOC_MESSAGES, serde_json::json!({"chatId": "client-work"})),
            (methods::MUTATE, serde_json::json!({"op": "setChatArchived", "chatId": "client-work"})),
            (methods::MUTATE, serde_json::json!({"op": "renameChat", "chatId": "client-work", "title": "x"})),
        ] {
            assert!(refused(gate.handle(method, params).await).contains("not created by this paired peer"), "{method}");
        }
        assert!(refused(gate.handle(methods::MUTATE, serde_json::json!({"op": "createChat", "chatId": "w0"})).await).contains("in a Space"));
        assert!(refused(gate.handle(methods::MUTATE, create("client-work", serde_json::json!({}))).await).contains("already in use"), "an existing chat is never claimed");
        assert!(
            refused(gate.handle(methods::MUTATE, create("w0", serde_json::json!({"sideOf": "client-work"}))).await).contains("not created by this paired peer"),
            "a side chat copies another chat's placement"
        );

        gate.handle(methods::MUTATE, create("w1", serde_json::json!({"parentChatId": "mac-manager"}))).await.unwrap();
        let forwarded = fake.forwarded(methods::MUTATE);
        assert_eq!(forwarded.len(), 1);
        assert!(forwarded[0].get("parentChatId").is_none(), "the engine never sees a parent it cannot look up");
        assert_eq!(seen(&gate, methods::WATCH_CHATS, "id").await, ["w1"]);
        assert_eq!(seen(&gate, methods::WATCH_SESSIONS, "chatId").await, ["w1"]);
        assert!(gate.handle(methods::QUEUE_MESSAGE, serde_json::json!({"chatId": "w1", "text": "go"})).await.is_ok());
        assert!(gate.handle(methods::MUTATE, serde_json::json!({"op": "setChatArchived", "chatId": "w1"})).await.is_ok());
        assert!(gate.handle(methods::MUTATE, create("w1", serde_json::json!({}))).await.is_ok(), "a retried create of its own chat passes");
    }

    #[tokio::test]
    async fn a_peer_with_own_scope_cannot_start_a_chat_outside_its_branches_and_worktrees() {
        let (_dir, registry) = registry();
        let fake = Fake::new(&[]);
        let gate = paired_gate(&registry, &fake, "fedora");
        let slug = crate::peer_git::peer_slug(&registry.list()[0].id);
        let refused_for = |extra: serde_json::Value| {
            let gate = gate.clone();
            async move { refused(gate.handle(methods::MUTATE, create("w9", extra)).await) }
        };
        assert!(refused_for(serde_json::json!({"cwd": "/etc"})).await.contains("only start a chat in its Space"));
        assert!(refused_for(serde_json::json!({"cwd": "relative"})).await.contains("only start a chat in its Space"));
        assert!(refused_for(serde_json::json!({"branch": "main"})).await.contains("branch it sent"));
        assert!(refused_for(serde_json::json!({"branch": "peer/someone-else/x"})).await.contains("branch it sent"));
        assert!(fake.forwarded(methods::MUTATE).is_empty());
        let own = serde_json::json!({"branch": format!("peer/{slug}/x")});
        gate.handle(methods::MUTATE, create("w9", own)).await.unwrap();

        // The same limits hold for the run request a peer queues later.
        let run = |request: serde_json::Value| serde_json::json!({"chatId": "w9", "command": {"kind": "run", "messageId": "m1", "request": request}});
        for (request, expect) in [
            (serde_json::json!({"cwd": "/etc"}), "can only run in"),
            (serde_json::json!({"cwd": "/repo", "worktree": {"repoPath": "/anywhere"}}), "create a worktree"),
            (serde_json::json!({"cwd": "/repo", "attachments": ["/etc/passwd"]}), "attach files"),
        ] {
            assert!(refused(gate.handle(methods::QUEUE_COMMAND, run(request)).await).contains(expect), "{expect}");
        }
        assert!(refused(gate.handle(methods::QUEUE_COMMAND, serde_json::json!({"chatId": "w9", "command": {"kind": "autoMessage", "request": {"cwd": "/etc"}}})).await).contains("can only run in"));

        // A pairing from before scopes is unchanged.
        let old = Fake::new(&[]);
        let legacy = paired_gate(&registry, &old, "laptop");
        registry.set_scope("laptop", PeerScope::All).unwrap();
        legacy.handle(methods::MUTATE, create("w8", serde_json::json!({"cwd": "/etc", "branch": "main"}))).await.unwrap();
    }

    #[tokio::test]
    async fn two_peers_never_see_each_others_chats() {
        let (_dir, registry) = registry();
        let fake = Fake::new(&[]);
        let fedora = paired_gate(&registry, &fake, "fedora");
        let laptop = paired_gate(&registry, &fake, "laptop");
        fedora.handle(methods::MUTATE, create("w1", serde_json::json!({}))).await.unwrap();
        laptop.handle(methods::MUTATE, create("w2", serde_json::json!({}))).await.unwrap();
        assert_eq!(seen(&fedora, methods::WATCH_CHATS, "id").await, ["w1"]);
        assert_eq!(seen(&laptop, methods::WATCH_CHATS, "id").await, ["w2"]);
        assert!(refused(laptop.handle(methods::QUEUE_MESSAGE, serde_json::json!({"chatId": "w1", "text": "x"})).await).contains("not created"));
        assert!(refused(laptop.handle(methods::MUTATE, create("w1", serde_json::json!({}))).await).contains("already in use"));
    }

    #[tokio::test]
    async fn a_pairing_from_before_scopes_keeps_reaching_every_chat_until_it_is_narrowed() {
        let dir = tempfile::tempdir().unwrap();
        let token = "legacy-token";
        // The file an older engine wrote: no scope, no chats, no reports.
        std::fs::write(
            dir.path().join(STATE_FILE),
            serde_json::json!({"peers": [{"id": "legacy-1", "label": "old-fedora", "tokenHash": hash(token), "createdAtMs": now_ms(), "lastUsedMs": now_ms()}]}).to_string(),
        )
        .unwrap();
        let registry = PeerRegistry::open(dir.path()).unwrap();
        assert_eq!(registry.list()[0].max_posture, PeerPostureCeiling::Ask);
        assert_eq!(registry.list()[0].scope, PeerScope::All);
        let fake = Fake::new(&["client-work"]);
        let gate = registry.authenticator(fake.clone())(Some(token), Some(CLIENT_ENGINE_LINK)).unwrap().service;
        assert_eq!(seen(&gate, methods::WATCH_CHATS, "id").await, ["client-work"], "an upgrade breaks nothing");
        assert!(gate.handle(methods::QUEUE_MESSAGE, serde_json::json!({"chatId": "client-work", "text": "x"})).await.is_ok());
        // Chats it creates are still recorded, so narrowing later keeps them.
        gate.handle(methods::MUTATE, serde_json::json!({"op": "createChat", "chatId": "w1"})).await.unwrap();

        assert_eq!(registry.set_scope("old-fedora", PeerScope::Own).unwrap(), 1);
        assert_eq!(seen(&gate, methods::WATCH_CHATS, "id").await, ["w1"], "narrowing applies to the open connection");
        assert!(refused(gate.handle(methods::QUEUE_MESSAGE, serde_json::json!({"chatId": "client-work", "text": "x"})).await).contains("not created"));
        assert_eq!(registry.set_scope("legacy-1", PeerScope::All).unwrap(), 1);
        assert_eq!(seen(&gate, methods::WATCH_CHATS, "id").await, ["client-work", "w1"]);
        assert!(registry.set_scope("nobody", PeerScope::Own).unwrap() == 0);
    }

    #[tokio::test]
    async fn a_new_pairing_starts_with_own_scope() {
        let (_dir, registry) = registry();
        pair(&registry, "fedora");
        assert_eq!(registry.list()[0].scope, PeerScope::Own);
    }

    #[tokio::test]
    async fn a_worker_report_waits_for_the_peer_and_survives_a_lost_acknowledgement() {
        let (dir, registry) = registry();
        let fake = Fake::new(&[]);
        let gate = paired_gate(&registry, &fake, "fedora");
        let other = paired_gate(&registry, &fake, "laptop");
        gate.handle(methods::MUTATE, create("w1", serde_json::json!({"parentChatId": "mac-manager"}))).await.unwrap();
        gate.handle(methods::MUTATE, create("w-orphan", serde_json::json!({}))).await.unwrap();

        let sink: &dyn RemoteReportSink = &*registry;
        assert!(sink.report("not-a-peer-chat", None, "x").is_none(), "other chats keep the local path");
        assert!(sink.report("w-orphan", None, "x").is_none(), "a worker with no named parent has nobody to tell");
        let first = sink.report("w1", Some("Build"), "STATUS: done").unwrap().unwrap();
        assert_eq!((first.parent_chat_id.as_str(), first.delivery.as_str()), ("mac-manager", "queuedForRemoteParent"));
        sink.report("w1", Some("Build"), "STATUS: done").unwrap().unwrap();
        assert!(sink.report("w1", None, "  ").unwrap().is_err(), "an empty report is refused");

        let waiting = |gate: Arc<dyn RpcService>| async move {
            let RpcReply::Value(value) = gate.handle(wire::PEER_REPORTS, serde_json::json!({})).await.unwrap() else { panic!("a value") };
            serde_json::from_value::<wire::PeerReportsReply>(value).unwrap().reports
        };
        let reports = waiting(gate.clone()).await;
        assert_eq!(reports.len(), 1, "a retried report is one report");
        assert_eq!((reports[0].chat_id.as_str(), reports[0].title.as_deref(), reports[0].parent_chat_id.as_str()), ("w1", Some("Build"), "mac-manager"));
        assert!(waiting(other.clone()).await.is_empty(), "another peer cannot see them");

        // The reply was lost: the same report is offered again, until it is acknowledged.
        assert_eq!(waiting(gate.clone()).await, reports);
        let reopened = PeerRegistry::open(dir.path()).unwrap();
        let fedora = registry.list().into_iter().find(|p| p.label == "fedora").unwrap().id;
        assert_eq!(reopened.pending_reports(&fedora, 0, 10).len(), 1, "a restart keeps what was not acknowledged");
        let ack = serde_json::json!({ "ids": [reports[0].id] });
        let RpcReply::Value(foreign) = other.handle(wire::PEER_REPORTS_ACK, ack.clone()).await.unwrap() else { panic!() };
        assert_eq!(foreign["removed"], 0, "another peer cannot acknowledge them");
        let RpcReply::Value(done) = gate.handle(wire::PEER_REPORTS_ACK, ack.clone()).await.unwrap() else { panic!() };
        assert_eq!(done["removed"], 1);
        assert!(waiting(gate.clone()).await.is_empty());
        let RpcReply::Value(again) = gate.handle(wire::PEER_REPORTS_ACK, ack).await.unwrap() else { panic!() };
        assert_eq!(again["removed"], 0, "a repeated acknowledgement is harmless");
    }

    #[tokio::test]
    async fn revoking_a_peer_drops_its_reports_and_chat_records_but_not_the_chats() {
        let (_dir, registry) = registry();
        let fake = Fake::new(&[]);
        let gate = paired_gate(&registry, &fake, "fedora");
        gate.handle(methods::MUTATE, create("w1", serde_json::json!({"parentChatId": "mac-manager"}))).await.unwrap();
        let sink: &dyn RemoteReportSink = &*registry;
        sink.report("w1", None, "STATUS: done").unwrap().unwrap();
        let id = registry.list()[0].id.clone();
        assert_eq!(registry.peer_counts(&id), (1, 1));
        assert_eq!(registry.revoke("fedora").unwrap(), 1);
        assert_eq!(registry.peer_counts(&id), (0, 0));
        assert!(sink.report("w1", None, "late").is_none(), "a revoked peer's workers report locally again");
        assert!(refused(gate.handle(methods::WATCH_CHATS, serde_json::json!({})).await).contains("no longer paired"));
        assert!(fake.chats.lock().unwrap().contains(&"w1".to_string()), "the chat itself is left for the owner");
    }

    #[tokio::test]
    async fn peer_only_methods_need_a_paired_peer_and_the_space_must_be_on_this_device() {
        let unpaired = PeerGate::new(Fake::new(&[]));
        assert!(refused(unpaired.handle(wire::PEER_REPORTS, serde_json::json!({})).await).contains("needs a paired device"));
        let (_dir, registry) = registry();
        let fake = Fake::new(&[]);
        let gate = paired_gate(&registry, &fake, "fedora");
        let far = serde_json::json!({"transferId": "transfer-1", "spaceId": "space-far", "branch": "x", "size": 0});
        assert!(refused(gate.handle(wire::PEER_GIT_APPLY, far).await).contains("not on this device"));
        let missing = serde_json::json!({"spaceId": "nope", "branch": "x"});
        assert!(refused(gate.handle(wire::PEER_GIT_BUNDLE, missing).await).contains("no such Space"));
        let routed = serde_json::json!({"targetDeviceId": "device-a", "transferId": "t", "offset": 0, "data": ""});
        assert!(refused(gate.handle(wire::PEER_GIT_PUT, routed).await).contains("another device"));
    }

    #[tokio::test(start_paused = true)]
    async fn narrowing_a_scope_ends_the_transcript_watches_it_no_longer_allows() {
        let (_dir, registry) = registry();
        let fake = Fake::new(&["client-work"]);
        let gate = paired_gate(&registry, &fake, "fedora");
        registry.set_scope("fedora", PeerScope::All).unwrap();
        gate.handle(methods::MUTATE, create("w1", serde_json::json!({"parentChatId": "mac-manager"}))).await.unwrap();

        let open = |chat: &'static str| {
            let gate = gate.clone();
            async move {
                let RpcReply::Stream(stream) = gate.handle(methods::WATCH_DOC_MESSAGES, serde_json::json!({ "chatId": chat })).await.unwrap() else { panic!("a stream") };
                stream
            }
        };
        let mut other = open("client-work").await;
        let mut own = open("w1").await;
        assert!(other.next().await.is_some(), "an `all` peer reads any chat");
        assert!(own.next().await.is_some());

        registry.set_scope("fedora", PeerScope::Own).unwrap();
        let ended = tokio::time::timeout(Duration::from_secs(10), other.next()).await.expect("an idle watch notices within seconds");
        assert!(ended.is_none(), "the watch on a chat it did not create ended");
        let still = tokio::time::timeout(Duration::from_secs(10), own.next()).await;
        assert!(still.is_err(), "the watch on its own chat stays open and quiet");

        // A revoked peer's watch ends as well.
        registry.revoke("fedora").unwrap();
        let ended = tokio::time::timeout(Duration::from_secs(10), own.next()).await.expect("ends");
        assert!(ended.is_none());
    }

    #[test]
    fn the_same_report_within_the_window_is_one_report_wherever_the_window_started() {
        let (_dir, registry) = registry();
        let peer = {
            let token = pair(&registry, "fedora");
            registry.identify(&token).unwrap().0
        };
        registry.claim_chat(&peer, "w1", Some("mac-manager")).unwrap();
        let queue = |text: &str, at: i64| registry.enqueue_report_at("w1", None, text, at).unwrap().unwrap();
        let t0 = 44_999; // the last millisecond of a 45-second boundary bucket
        queue("STATUS: done", t0);
        queue("STATUS: done", t0 + 2);
        queue("STATUS: done", t0 + REPORT_DEDUPE_MS - 1);
        assert_eq!(registry.pending_reports(&peer, 0, 10).len(), 1, "a retry just past a bucket boundary is not a second report");

        // Collected already: a late retry of the lost reply is still the same report.
        let id = registry.pending_reports(&peer, 0, 10)[0].id.clone();
        registry.ack_reports(&peer, &[id]).unwrap();
        queue("STATUS: done", t0 + 1_000);
        assert!(registry.pending_reports(&peer, 0, 10).is_empty());

        // Different text, or the same text once the window has passed, is a new report.
        queue("STATUS: blocked", t0 + 1_000);
        queue("STATUS: done", t0 + REPORT_DEDUPE_MS);
        let texts: Vec<String> = registry.pending_reports(&peer, 0, 10).into_iter().map(|r| r.text).collect();
        assert_eq!(texts, ["STATUS: blocked", "STATUS: done"]);
        let ids: HashSet<String> = registry.pending_reports(&peer, 0, 10).into_iter().map(|r| r.id).collect();
        assert_eq!(ids.len(), 2);
    }

    #[test]
    fn reports_can_be_read_past_the_ones_a_collector_could_not_deliver() {
        let (_dir, registry) = registry();
        let peer = {
            let token = pair(&registry, "fedora");
            registry.identify(&token).unwrap().0
        };
        registry.claim_chat(&peer, "w1", Some("mac-manager")).unwrap();
        for n in 0..5 {
            registry.enqueue_report_at("w1", None, &format!("report {n}"), 1_000 * (n + 1)).unwrap();
        }
        let texts = |skip| registry.pending_reports(&peer, skip, 2).into_iter().map(|r| r.text).collect::<Vec<_>>();
        assert_eq!(texts(0), ["report 0", "report 1"]);
        assert_eq!(texts(2), ["report 2", "report 3"]);
        assert_eq!(texts(4), ["report 4"]);
        assert!(texts(9).is_empty());
    }

    #[test]
    fn only_loopback_and_tailnet_addresses_may_listen() {
        for ok in ["127.0.0.1:27700", "100.101.102.103:27700", "[::1]:27700", "[fd7a:115c:a1e0::1]:27700"] {
            assert!(peer_listen_allowed(&ok.parse().unwrap()), "{ok}");
        }
        for bad in ["0.0.0.0:27700", "192.168.1.20:27700", "10.0.0.5:27700", "100.128.0.1:27700", "[::]:27700"] {
            assert!(!peer_listen_allowed(&bad.parse().unwrap()), "{bad}");
        }
    }

    #[tokio::test]
    async fn the_listener_refuses_an_address_off_the_tailnet() {
        let (_dir, registry) = registry();
        let error = serve_peer_link("0.0.0.0:27700".parse().unwrap(), registry, Arc::new(Echo)).await.unwrap_err();
        assert_eq!(error.kind(), std::io::ErrorKind::InvalidInput);
    }

    fn lead(item: &str, paths: &[&str]) -> PeerLeadClaim {
        PeerLeadClaim { item_id: item.into(), owned_paths: paths.iter().map(|p| (*p).to_string()).collect() }
    }

    fn live_lead_chats(registry: &PeerRegistry, peer: &str) -> Vec<String> {
        let mut chats: Vec<String> = registry.live_leads(peer, &HashSet::new()).into_iter().map(|l| l.chat_id).collect();
        chats.sort();
        chats
    }

    #[test]
    fn a_lead_hand_off_moves_the_slot_and_the_lease_to_the_successor() {
        let (_dir, registry) = registry();
        let token = pair(&registry, "mac");
        let (peer, _) = registry.identify(&token).unwrap();
        let none = HashSet::new();
        registry.claim_chat_as(&peer, "lead-1", Some("mgr"), Some(&lead("item-1", &["crates/a/**"])), &none).unwrap();
        for n in 2..=4 {
            registry.claim_chat_as(&peer, &format!("lead-{n}"), Some("mgr"), Some(&lead(&format!("item-{n}"), &[&format!("crates/l{n}/**")])), &none).unwrap();
        }
        registry.transfer_lead("lead-1", "lead-1b").unwrap();
        // Counted once: still four Leads, and a fifth is refused.
        assert_eq!(live_lead_chats(&registry, &peer), ["lead-1b", "lead-2", "lead-3", "lead-4"]);
        let fifth = registry.claim_chat_as(&peer, "lead-5", Some("mgr"), Some(&lead("item-5", &["crates/e/**"])), &none).unwrap_err();
        assert!(fifth.contains("Leads"), "{fifth}");
        // The lease is the successor's: an overlapping Lead is refused while it holds it.
        // (A slot is freed by archiving a Lead, so only the lease can refuse the next one.)
        let archived: HashSet<String> = ["lead-4".to_string()].into();
        let overlap = registry.claim_chat_as(&peer, "lead-6", Some("mgr"), Some(&lead("item-6", &["crates/a/src/**"])), &archived).unwrap_err();
        assert!(overlap.contains("subtree lease"), "{overlap}");
        // The successor keeps the remote parent (reports still go to the Manager) and the item.
        assert_eq!(registry.remote_parent("lead-1b"), Some((peer.clone(), "mgr".to_string())));
        assert_eq!(registry.lead_item_of("lead-1b").as_deref(), Some("item-1"));
        // The predecessor holds nothing and reports nowhere, but the peer can still read it.
        assert_eq!(registry.remote_parent("lead-1"), None);
        assert_eq!(registry.lead_item_of("lead-1"), None);
        assert!(registry.access(&peer).unwrap().allows("lead-1"));
        assert!(registry.access(&peer).unwrap().allows("lead-1b"));
    }

    #[test]
    fn a_lead_hand_off_repeated_or_undone_changes_nothing_more() {
        let (_dir, registry) = registry();
        let token = pair(&registry, "mac");
        let (peer, _) = registry.identify(&token).unwrap();
        registry.claim_chat_as(&peer, "lead-1", Some("mgr"), Some(&lead("item-1", &[])), &HashSet::new()).unwrap();
        assert!(registry.transfer_lead("lead-1", "lead-1b").unwrap(), "the first try moves the role");
        assert!(!registry.transfer_lead("lead-1", "lead-1b").unwrap(), "a replay moves nothing, so there is nothing to undo");
        assert_eq!(live_lead_chats(&registry, &peer), ["lead-1b"]);
        // A failed hand-off that did move the role gives it back.
        assert!(registry.transfer_lead("lead-1b", "lead-1").unwrap());
        assert_eq!(live_lead_chats(&registry, &peer), ["lead-1"]);
        // A chat that is no Lead (a Worker, or no peer chat at all) is left alone.
        registry.claim_chat(&peer, "worker", Some("mgr")).unwrap();
        registry.transfer_lead("worker", "worker-2").unwrap();
        registry.transfer_lead("unknown", "unknown-2").unwrap();
        assert_eq!(registry.remote_parent("worker"), Some((peer.clone(), "mgr".to_string())));
        assert_eq!(registry.remote_parent("worker-2"), None);
        assert_eq!(live_lead_chats(&registry, &peer), ["lead-1"]);
    }

    #[test]
    fn a_lead_hand_off_never_takes_a_chat_of_another_peer_or_another_role() {
        let (_dir, registry) = registry();
        let (mac, _) = registry.identify(&pair(&registry, "mac")).unwrap();
        let (pc, _) = registry.identify(&pair(&registry, "pc")).unwrap();
        let none = HashSet::new();
        registry.claim_chat_as(&mac, "lead-1", Some("mgr"), Some(&lead("item-1", &[])), &none).unwrap();
        registry.claim_chat_as(&pc, "other", Some("mgr2"), None, &none).unwrap();
        registry.claim_chat_as(&mac, "lead-2", Some("mgr"), Some(&lead("item-2", &[])), &none).unwrap();
        assert!(registry.transfer_lead("lead-1", "other").is_err(), "another peer's chat");
        assert!(registry.transfer_lead("lead-1", "lead-2").is_err(), "a chat that holds a Lead role already");
        assert_eq!(live_lead_chats(&registry, &mac), ["lead-1", "lead-2"]);
        assert!(live_lead_chats(&registry, &pc).is_empty());
    }
}
