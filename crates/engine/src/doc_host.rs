//! DocHost — per-chat `SessionDoc` handles: snapshot persistence (debounced), edge room
//! sync (offline-tolerant), and the HOST-ONLY durable command executor.
//!
//! Pragmatic port of zeron's `session-docs.ts` + the `main.ts` executor (spec:
//! feature-inventory §3.3, ARCHITECTURE §2 "command plane"):
//! - the doc IS the outbox: commands and user entries commit locally and sync whenever a
//!   room connection exists; the engine is fully functional with sync disabled;
//! - on every doc change (local commit or remote import) the handle re-emits the joined
//!   transcript to watchers, drains pending commands, and schedules a snapshot save;
//! - command drain: evaluate via `evaluate_command` (with the DocsStore processed
//!   ledger), mark processed BEFORE execute, execute through the sessions engine, then
//!   write the outcome status back into the doc as the sole outcome writer.
//!
//! Chat ownership is gated on the workspace doc (`chats[chat_id].deviceId`), with
//! claim-on-first-command for unknown chats. Queueing a command for a chat hosted on
//! another device POSTs a durable nudge to that device's room (§7 cold-chat delivery);
//! the host's relay receives it and warm-opens the doc, which drains the queue.

use std::collections::{HashMap, HashSet};
use std::path::Path;
use std::sync::atomic::{AtomicBool, AtomicI64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, OnceLock, PoisonError, Weak};

use base64::Engine as _;
use serde::Serialize;
use sha2::{Digest as _, Sha256};
use tokio::sync::watch;
use tokio_util::sync::CancellationToken;
use tokio_util::task::TaskTracker;

use mast_doc::{
    COMMAND_DEFAULT_TTL_MS, CommandBasedOn, CommandDisposition, DocError, EvaluationContext,
    MessagePart, MessageRole, MessageStatus, QueueDeliveryGate, QueuedMessage, SessionCommandEntry,
    SessionCommandPayload, SessionCommandStatus, SessionDoc, SessionMessageEntry, evaluate_command,
    join_continuation_entries,
};
use mast_proto::{
    ConversationSourceContext, HarnessId, InstructionDelivery, InstructionEnvelope,
    InstructionRevisionPin, InstructionTransition, UserInputAnswer, UserInputQuestion,
};
use mast_sync::DocsStore;

use crate::http_error::describe_http_error;
use crate::instruction_delivery::{self, PinResolution, RevisionWait};
use crate::instruction_registry::InstructionRegistry;
use crate::project_actions::{
    ProjectActionSetupHandoff, ProjectActionsStore, launch_project_setup_action,
};
use crate::sessions::{REVIVAL_COMMAND_PREFIX, SessionsEngine, SteerOutcome};
use crate::workspace_host::WorkspaceHost;
use crate::{EngineError, Terminals, new_id, now_ms};

const TOOL_BLOB_CACHE_DIR: &str = "tool-blobs";

/// Parsed sidecar identity. Keeping validation in one place means the local
/// cache has exactly the same path-safety contract as the edge route.
pub(crate) struct ToolBlobKey<'a> {
    pub chat_id: &'a str,
    /// Harness tool id, without the transport-only `.diff` suffix.
    pub part_id: &'a str,
    pub is_diff: bool,
    cache_name: &'a str,
}

pub(crate) fn parse_tool_blob_ref(blob_ref: &str) -> Result<ToolBlobKey<'_>, EngineError> {
    let Some((chat_id, cache_name)) = blob_ref.split_once('/') else {
        return Err(EngineError::Other(format!("bad blob ref: {blob_ref}")));
    };
    let valid = !chat_id.is_empty()
        && chat_id.len() <= 128
        && chat_id
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-')
        && !cache_name.is_empty()
        && cache_name.len() <= 200
        && cache_name
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"._:#~-".contains(&b));
    if !valid {
        return Err(EngineError::Other(format!("bad blob ref: {blob_ref}")));
    }
    let (part_id, is_diff) = cache_name
        .strip_suffix(".diff")
        .map_or((cache_name, false), |part| (part, true));
    if part_id.is_empty() {
        return Err(EngineError::Other(format!("bad blob ref: {blob_ref}")));
    }
    Ok(ToolBlobKey {
        chat_id,
        part_id,
        is_diff,
        cache_name,
    })
}

/// Debounce window for local snapshot saves after a doc change.
const SNAPSHOT_DEBOUNCE_MS: u64 = 1_000;

/// An edit client renews every 20s. Sixty seconds tolerates two missed
/// heartbeats without turning a vanished client into an invisible permanent
/// lock. Expiry fails closed into ReviewRequired rather than releasing.
pub const QUEUE_EDIT_LEASE_MS: i64 = 60_000;

/// Warm-doc LRU: how many unwatched, run-less docs stay fully open. Everything
/// beyond this (and beyond [`mast_doc::DOC_LRU_BYTE_BUDGET`]) is evicted
/// oldest-access-first — reopening from the SQLite snapshot measured within
/// ~11ms of a warm doc, so the cap trades no perceptible open latency.
const WARM_DOC_CAP: usize = 12;

/// Resident-memory estimate per compressed snapshot byte. Loro snapshots are
/// columnar+compressed; the in-memory doc plus mirror runs well above the blob
/// size. A rough multiplier is enough here — the budget is a safety ceiling,
/// the count cap does the day-to-day work.
const RESIDENT_BYTES_PER_SNAPSHOT_BYTE: usize = 6;

/// Floor per open doc (room socket buffers, tasks) regardless of content size.
const DOC_RESIDENT_FLOOR_BYTES: usize = 512 * 1024;

/// Docs touched this recently are never evicted. Closes the open→attach race:
/// `open()` returns a handle, and until the caller's `watch_messages` lands
/// the doc is unwatched and unpinned — a concurrent eviction would orphan the
/// watcher on a roomless doc that renders once and never updates again.
const EVICT_MIN_IDLE_MS: i64 = 30_000;

/// Queued-attachment transfer pacing: chunk pushes are bounded per call (a
/// stalled-but-open relay link never fails on its own) and a timeout marks
/// the link suspect; attempts retry on this backoff, cut short by the online
/// bus / system wake.
const TRANSFER_CHUNK_B64: usize = 60_000;
/// Pause between attempts to confirm a handed-off chat stopped, doubling up to
/// the cap (the interrupt itself waits about 5 s for the run to settle).
const STOP_RETRY_BASE: std::time::Duration = std::time::Duration::from_millis(250);
const STOP_RETRY_CAP: std::time::Duration = std::time::Duration::from_secs(10);

/// Keeps a chat's pending commands from running for the short window between
/// queueing a hand-off's successor turn and the hand-off's commit; dropping it
/// releases them. After the commit the registry holds the successor instead.
pub(crate) struct FirstDispatchHold {
    host: DocHost,
    chat: String,
}

impl Drop for FirstDispatchHold {
    fn drop(&mut self) {
        {
            let mut holds = lock(&self.host.inner.first_dispatch_holds);
            // One count per guard: a replay's guard releasing early must not
            // release the first launch's hold.
            if let Some(count) = holds.get_mut(&self.chat) {
                *count -= 1;
                if *count == 0 {
                    holds.remove(&self.chat);
                }
            }
        }
        self.host.kick_command_drain(&self.chat);
    }
}

const TRANSFER_CHUNK_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(30);
const TRANSFER_COMMIT_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(60);
const TRANSFER_BACKOFF_BASE: std::time::Duration = std::time::Duration::from_secs(2);
const TRANSFER_BACKOFF_CAP: std::time::Duration = std::time::Duration::from_secs(30);
/// A command whose attachment bytes are still in transit waits at most this
/// long before the drain rejects it loudly (and the transfer task gives up on
/// the same clock) — a chat must never wedge behind bytes that aren't coming.
const ATTACHMENT_WAIT_MAX: std::time::Duration = std::time::Duration::from_secs(15 * 60);
const ATTACHMENT_WAIT_MAX_MS: i64 = ATTACHMENT_WAIT_MAX.as_millis() as i64;
/// Re-check cadence while a chat's queue is deferred on in-transit bytes
/// (the happy path is event-driven — UploadCommit kicks the drain — this
/// timer only covers the give-up transition and missed kicks).
const ATTACHMENT_WAIT_RECHECK: std::time::Duration = std::time::Duration::from_secs(30);

/// Transfer attempt outcome: transient failures retry (the link may heal),
/// permanent ones stop (the host actively refused, or the bytes are gone).
enum TransferError {
    Transient(String),
    Permanent(String),
}

/// Peer-relay delivery fallback pacing (`spawn_command_delivery`): the grace
/// the normal rows→edge path gets before the relay road opens, the poll while
/// waiting, the relay retry curve, its per-call deadline, and the give-up cap
/// (the command stays durably queued in the doc regardless).
const ROWS_GRACE: std::time::Duration = std::time::Duration::from_secs(10);
const ROWS_POLL: std::time::Duration = std::time::Duration::from_secs(1);
const RELAY_BACKOFF_BASE: std::time::Duration = std::time::Duration::from_secs(5);
const RELAY_BACKOFF_CAP: std::time::Duration = std::time::Duration::from_secs(30);
const RELAY_CALL_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(20);
const RELAY_GIVE_UP: std::time::Duration = std::time::Duration::from_secs(15 * 60);
/// Hosts below this stamped engine version don't serve `RelayCommand`.
const RELAY_MIN_VERSION: (u64, u64, u64) = (0, 2, 12);

/// Edge connection config. The bearer is a **provider**, never a snapshot:
/// every room (re)connect and HTTP request re-reads it, so WorkOS access-token
/// refreshes (~1h expiry) take effect without an engine restart. Dev bearers
/// (which never expire) ride the same seam as a [`mast_rpc::StaticToken`].
#[derive(Clone)]
pub struct EdgeConfig {
    /// Edge base URL (`http(s)://…`); rewritten to `ws(s)` for the room socket.
    pub url: String,
    /// Fresh-bearer provider (the relay's `TokenSource`), consulted per
    /// connect/request. Temporary failures preserve the signed-in session.
    pub token: Arc<dyn mast_rpc::TokenSource>,
    /// This engine's device id, carried on room dials (`&device=`) so the
    /// edge can attribute sockets in logs. Debugging the 2026-08-04 deaf
    /// socket meant reverse-engineering devices from rotating IPv6 privacy
    /// addresses; never again. Empty = omitted (tests).
    pub device_id: String,
}

impl std::fmt::Debug for EdgeConfig {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("EdgeConfig")
            .field("url", &self.url)
            .field("token", &"<provider>")
            .finish()
    }
}

impl EdgeConfig {
    pub fn new(url: impl Into<String>, token: Arc<dyn mast_rpc::TokenSource>) -> Self {
        Self {
            url: url.into(),
            token,
            device_id: String::new(),
        }
    }

    /// Attribute this engine's room sockets in edge logs.
    pub fn with_device(mut self, device_id: impl Into<String>) -> Self {
        self.device_id = device_id.into();
        self
    }

    /// Fixed bearer — dev mode and tests, where tokens never expire.
    pub fn with_static_token(url: impl Into<String>, token: impl Into<String>) -> Self {
        Self::new(url, Arc::new(mast_rpc::StaticToken(token.into())))
    }

    /// The current bearer, or a distinct signed-out/temporarily-unavailable error.
    pub async fn bearer(&self) -> Result<String, mast_rpc::TokenError> {
        self.token.token().await
    }

    pub fn token_changes(&self) -> Option<tokio::sync::watch::Receiver<u64>> {
        self.token.subscribe()
    }

    /// A per-dial room URL provider for `path` (e.g. `/session/{chatId}/ws`):
    /// the bearer is re-fetched before every connect, so reconnects after a
    /// token expiry present a fresh `?token=` instead of the boot-time one.
    pub fn room_url(&self, path: impl Into<String>) -> Arc<dyn mast_sync::UrlProvider> {
        let ws_base = self.url.replacen("http", "ws", 1);
        Arc::new(EdgeRoomUrl {
            base: format!("{}{}", ws_base.trim_end_matches('/'), path.into()),
            token: self.token.clone(),
            device_id: self.device_id.clone(),
        })
    }
}

struct EdgeRoomUrl {
    base: String,
    token: Arc<dyn mast_rpc::TokenSource>,
    device_id: String,
}

impl mast_sync::UrlProvider for EdgeRoomUrl {
    fn url(&self) -> futures::future::BoxFuture<'static, Result<String, mast_sync::SyncError>> {
        let token = self.token.clone();
        let base = self.base.clone();
        let device = self.device_id.clone();
        Box::pin(async move {
            let token = token.token().await.map_err(mast_sync::SyncError::from)?;
            let mut url = format!("{base}?token={token}");
            if !device.is_empty() {
                url.push_str(&format!("&device={device}"));
            }
            Ok(url)
        })
    }
}

#[derive(Debug, Clone)]
pub struct DocHostConfig {
    pub device_id: String,
    /// Harness for doc-command runs on chats without a workspace `config` row.
    pub default_harness: HarnessId,
    /// When present, each opened chat joins its edge session room. `None` = fully
    /// offline operation (local snapshots only).
    pub edge: Option<EdgeConfig>,
}

struct DocHostInner {
    store: Arc<DocsStore>,
    /// Orchestrator wake messages in flight (user-first: a user message
    /// pulls or interrupts them, see `yield_event_turn_to_user`).
    event_turns: Arc<crate::orchestrator_wakes::EventTurns>,
    config: DocHostConfig,
    /// Set-once (first wins), cleared by `shutdown_workers`: sessions and
    /// doc-host reference each other through Arcs, so a retired runtime's
    /// graph only drops once this back-edge is severed.
    sessions: Mutex<Option<SessionsEngine>>,
    workspace: OnceLock<WorkspaceHost>,
    /// Worktree materialization for Run commands (see `set_repos`).
    repos: OnceLock<crate::repos::Repos>,
    /// Work Outline execution-scope gate (contract 6.3): validates a bound
    /// Chat's captured binding at every dispatch. Built lazily from the
    /// workspace host and repos unless a test wires its own probe.
    execution_scope: OnceLock<crate::execution_scope::ExecutionScopeService>,
    project_action_runtime: OnceLock<(ProjectActionsStore, Terminals)>,
    /// Cancels every worker spawned through `spawn_worker` — the loops'
    /// own exit conditions (weak handle death, closed channels) don't cover
    /// runtime replacement, where Edge-capable tasks must stop doing
    /// network work even while something still pins the graph.
    shutdown: CancellationToken,
    edge_disconnected: AtomicBool,
    /// Tracks every spawned worker so `shutdown_workers` can await them.
    tasks: TaskTracker,
    handles: Mutex<HashMap<String, Arc<ChatDocHandle>>>,
    /// Handles the LRU took out of `handles` whose final snapshot save is
    /// still running: queue peeks read them, not the older snapshot.
    evicting: Mutex<HashMap<String, Arc<ChatDocHandle>>>,
    /// Whether each closed doc's send queue holds anything, against the
    /// stamp of the snapshot it was read from (bug daf1a2fd): wake checks
    /// read this instead of decoding the whole snapshot every time.
    queue_hints: Mutex<HashMap<String, (mast_sync::SnapshotStamp, bool)>>,
    /// Predecessors whose queue forward waits for a successor's pending first
    /// command, by successor: the successor's next command drain kicks them,
    /// so the rows move when it runs, not on the next backoff tick.
    forward_waiters: Mutex<HashMap<String, HashSet<String>>>,
    /// Absorbed side-chat rows still in a main chat's queue, by side chat.
    side_absorbs: Mutex<HashMap<String, crate::side_chat::PendingAbsorb>>,
    /// Serialize cold opens without blocking access to already-live handles.
    opening: Mutex<()>,
    /// chat2 seeds in flight (one per chat — reopen storms must not race
    /// duplicate rebuild+checkpoint POSTs; benign server-side, wasteful).
    seeding: Mutex<HashSet<String>>,
    /// chat2 quiet-waiters armed (one per chat): the cutover watcher re-arms
    /// on every registry change, and a long run would stack a tick loop per
    /// change without this.
    seed_waiting: Mutex<HashSet<String>>,
    /// Attachment-wait re-drain timers armed (one per chat): a command
    /// deferred on in-transit attachment bytes re-checks on a cadence, and
    /// each deferral must not stack another timer.
    drain_waiting: Mutex<HashSet<String>>,
    /// Uploads store (engine assembly) — resolves `pending://` attachment
    /// refs and jails transfer reads to the uploads dir.
    uploads: OnceLock<crate::uploads::Uploads>,
    /// Connectivity watch (`WatchConnectivity`): lazily-started monitor
    /// publishes the edge posture on change (see `watch_connectivity`).
    connectivity: OnceLock<watch::Sender<mast_proto::Connectivity>>,
    connectivity_started: AtomicBool,
    /// In-flight queued-attachment transfers, published per landed chunk
    /// (see `watch_transfers`). Entries live exactly as long as bytes are
    /// moving: added when a file's push starts, removed on commit or failure
    /// (a retry re-adds), so consumers can render a real percent while the
    /// relay leg runs and fall back to indeterminate otherwise.
    transfers: watch::Sender<Vec<mast_proto::TransferProgress>>,
    connectivity_grace: Mutex<DegradeGrace>,
    /// Command ids currently BETWEEN mark-processed and their resolution in a
    /// drain. Distinguishes "executing right now" from "consumed by the
    /// ledger but dead" (a crash between mark and resolve): the drain
    /// terminalizes the latter as Rejected instead of leaving a forever-
    /// Pending entry no retry could ever reach (2026-08-19 swallowed-send).
    executing: Mutex<HashSet<String>>,
    /// Chats whose pending commands wait, in memory only: a hand-off's
    /// successor does not start its first turn until the predecessor's has
    /// ended. A restart drops it, which is why the commit already protects the
    /// predecessor.
    first_dispatch_holds: Mutex<HashMap<String, usize>>,
    /// Handed-off chats whose stop is being confirmed right now, so one loop
    /// runs per chat however many callers ask.
    stopping: Mutex<HashSet<String>>,
    /// Chats whose hand-off first turn is being re-issued right now (by the
    /// launch task or by the sweep), so only one of them mints the attempt.
    first_turn_retries: Mutex<HashSet<String>>,
    /// Peer links (engine assembly, edge runtimes only) — the transport that
    /// pushes queued attachment bytes to a remote host.
    links: OnceLock<Arc<mast_rpc::LinkCache>>,
    /// Shared client for sidecar blob PUT/GET (30s timeout, uploads.rs
    /// discipline — diff_sync's untimed client hung on dead links).
    http: reqwest::Client,
    /// Work Outline registry seam (engine assembly): resolves pinned
    /// instruction revisions and records delivered Execution Sessions.
    instruction_registry: Mutex<Option<Arc<dyn InstructionRegistry>>>,
    /// Bounded wait for a pinned revision that has not synced yet.
    revision_wait: Mutex<RevisionWait>,
    /// When each deferred instruction-bearing command first waited on its
    /// revision (the wait is bounded from here, not from `issued_at`, so a
    /// command that sat offline is not rejected the moment its host returns).
    revision_wait_started: Mutex<HashMap<String, std::time::Instant>>,
}

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

/// How long another device's unsettled delivery claim is left alone before
/// this host treats the delivery as interrupted.
const FOREIGN_DELIVERY_CLAIM_GRACE_MS: i64 = 10 * 60 * 1000;

// Only the host issues lease IDs. Ordinary edit leases are bare new_id()
// values, and each client-supplied lease must match the row's stored ID.
const STEER_RECOVERY_LEASE_PREFIX: &str = "mast-steer-recovery:";


/// Prompt-only line between held notes and a person's own message. Never
/// written to the transcript.
const HELD_BOUNDARY_LINE: &str = "[Mast system message, not from the user: the messages above are held instructions from other chats. The user's own message follows.]";

/// Prompt-only line before a held note's header, in Eastern time.
fn held_since_line(since_ms: i64) -> String {
    let when = chrono::DateTime::from_timestamp_millis(since_ms)
        .map(|utc| utc.with_timezone(&chrono_tz::America::New_York).format("%Y-%m-%d %H:%M %Z").to_string())
        .unwrap_or_else(|| "an unknown time".into());
    format!("[Mast system message: the next message was held since {when}.]")
}

pub(crate) fn is_held_row(row: &QueuedMessage) -> bool {
    matches!(row.delivery_gate, Some(QueueDeliveryGate::HeldUntilWork { .. }))
}

fn is_steer_recovery_lease(lease_id: &str) -> bool {
    lease_id.starts_with(STEER_RECOVERY_LEASE_PREFIX)
}

fn steer_recovery_lease(generation: &str) -> String {
    format!("{STEER_RECOVERY_LEASE_PREFIX}{generation}")
}

/// Put a taken queue row back after a failed send, with the instruction pin
/// it captured at queue time and its context-reset confirmation. A send the
/// host refused with `instructionContextResetRequired` gets the typed gate
/// on the row (durable and visible; it blocks the queue head until the user
/// confirms) and returns `true`.
fn restore_queued(
    handle: &ChatDocHandle,
    index: usize,
    item: &QueuedMessage,
    pin: Option<&InstructionRevisionPin>,
    reset_confirmed: bool,
    error: Option<&EngineError>,
) -> bool {
    let _ = handle.doc.insert_queued(index, item);
    if let Some(pin) = pin {
        let _ = handle.doc.set_queued_instructions(&item.id, pin);
    }
    if reset_confirmed {
        let _ = handle
            .doc
            .set_queued_context_reset_confirmed(&item.id, true);
    }
    // The row is queued again, so its delivery claim is settled. When the
    // reinsert failed the claim stays, and the next start restores the row.
    if handle.doc.has_queued_id(&item.id) {
        let _ = handle.doc.clear_delivery_claim(&item.id);
    }
    let gated = match error {
        Some(EngineError::InstructionDelivery(rejection)) => match &rejection.outcome {
            mast_proto::InstructionDeliveryOutcome::InstructionContextResetRequired {
                harness,
                revision_id,
                revision_hash,
                previous_revision_id,
                ..
            } => {
                let gate = QueueDeliveryGate::InstructionContextResetRequired {
                    harness: *harness,
                    revision_id: revision_id.clone(),
                    revision_hash: revision_hash.clone(),
                    previous_revision_id: previous_revision_id.clone(),
                    since_ms: now_ms(),
                };
                handle
                    .doc
                    .set_queued_delivery_gate(&item.id, Some(&gate))
                    .unwrap_or(false)
            }
            _ => false,
        },
        _ => false,
    };
    handle.publish_queue();
    gated
}

/// Refused sends still waiting on the user: `run` / `runWithInstructions`
/// commands the host rejected with a typed outcome, whose message never
/// landed, with no later command for the same message id, within the
/// command TTL. Cheap when nothing was refused (the transcript is read only
/// when a candidate exists).
fn rejected_sends(doc: &SessionDoc, now: i64) -> Vec<mast_proto::InstructionRejectedSend> {
    let outcomes = doc.command_outcomes();
    if outcomes.is_empty() {
        return Vec::new();
    }
    let Ok(commands) = doc.read_commands() else {
        return Vec::new();
    };
    let message_of = |c: &SessionCommandEntry| match &c.payload {
        SessionCommandPayload::Run {
            request,
            message_id,
        }
        | SessionCommandPayload::RunWithInstructions {
            request,
            message_id,
            ..
        } => Some((message_id.clone(), request.clone())),
        _ => None,
    };
    let candidates: Vec<_> = commands
        .iter()
        .filter(|c| {
            c.status == SessionCommandStatus::Rejected
                && now.saturating_sub(c.issued_at) < COMMAND_DEFAULT_TTL_MS
        })
        .filter_map(|c| {
            let outcome = outcomes.get(&c.id)?.clone();
            let (message_id, request) = message_of(c)?;
            let superseded = commands.iter().any(|o| {
                o.id != c.id
                    && o.issued_at >= c.issued_at
                    && message_of(o).is_some_and(|(mid, _)| mid == message_id)
            });
            (!superseded).then_some((c, message_id, request, outcome))
        })
        .collect();
    if candidates.is_empty() {
        return Vec::new();
    }
    let landed: HashSet<String> = doc
        .read_entries()
        .unwrap_or_default()
        .into_iter()
        .map(|e| e.id)
        .collect();
    candidates
        .into_iter()
        .filter(|(_, message_id, _, _)| !landed.contains(message_id))
        .map(|(c, message_id, mut request, outcome)| {
            request.instructions = None;
            mast_proto::InstructionRejectedSend {
                command_id: c.id.clone(),
                message_id,
                request,
                issued_at: c.issued_at,
                outcome,
                message: c.resolution.clone().unwrap_or_default(),
            }
        })
        .collect()
}

/// The queued-attachment transfers a command's `pending://` refs imply —
/// shared by the retry escort and the retry re-issue.
fn command_transfers(entry: &SessionCommandEntry) -> Vec<crate::uploads::AttachmentTransfer> {
    let refs: Vec<String> = match &entry.payload {
        SessionCommandPayload::Run { request, .. }
        | SessionCommandPayload::RunWithInstructions { request, .. }
        | SessionCommandPayload::AutoMessage { request, .. } => request
            .attachments
            .iter()
            .filter(|p| crate::uploads::is_pending_ref(p))
            .cloned()
            .collect(),
        SessionCommandPayload::Steer { prompt, .. } => crate::uploads::pending_refs_in(prompt),
        _ => Vec::new(),
    };
    refs.iter()
        .filter_map(|r| crate::uploads::parse_pending_ref(r))
        .map(
            |(upload_id, file_name)| crate::uploads::AttachmentTransfer {
                upload_id: upload_id.to_string(),
                file_name: file_name.to_string(),
            },
        )
        .collect()
}

/// Retires a transfer's progress entry on drop — the one exit point for
/// `push_attachments`' many returns (commit landed, chunk timeout, host
/// refusal), so no failure path can leave a phantom ring behind.
struct TransferProgressGuard<'a> {
    host: &'a DocHost,
    upload_id: &'a str,
}

impl Drop for TransferProgressGuard<'_> {
    fn drop(&mut self) {
        self.host.transfer_progress_clear(self.upload_id);
    }
}

/// How long raw degradation must persist before connectivity reports it.
/// Room joins, idle-link wakes, and navigation dials resolve well under a
/// second on healthy networks; real outages outlive this comfortably. Recovery
/// is never delayed.
const DEGRADE_GRACE: std::time::Duration = std::time::Duration::from_secs(4);

/// One tracked degradation source in [`DegradeGrace`].
enum GraceKey<'a> {
    OsPath,
    Registry,
    Chat(&'a str),
}

/// Show-slow / hide-fast hysteresis over raw connectivity signals. Pure over
/// injected `Instant`s so the grace window is unit-testable.
#[derive(Default)]
struct DegradeGrace {
    os_path: Option<std::time::Instant>,
    registry: Option<std::time::Instant>,
    chats: HashMap<String, std::time::Instant>,
}

impl DegradeGrace {
    /// Feed one raw sample; returns whether to REPORT the source as degraded.
    /// Healthy clears the timer instantly; degraded reports only once it has
    /// persisted for [`DEGRADE_GRACE`].
    fn degraded(&mut self, key: GraceKey, raw: bool, now: std::time::Instant) -> bool {
        let slot: &mut Option<std::time::Instant> = match key {
            GraceKey::OsPath => &mut self.os_path,
            GraceKey::Registry => &mut self.registry,
            GraceKey::Chat(id) => {
                if raw && !self.chats.contains_key(id) {
                    self.chats.insert(id.to_string(), now);
                }
                match self.chats.get_mut(id) {
                    Some(_) if !raw => {
                        self.chats.remove(id);
                        return false;
                    }
                    Some(since) => return now.duration_since(*since) >= DEGRADE_GRACE,
                    None => return false,
                }
            }
        };
        if !raw {
            *slot = None;
            return false;
        }
        let since = *slot.get_or_insert(now);
        now.duration_since(since) >= DEGRADE_GRACE
    }

    /// Drop timers for chats that no longer have open docs.
    fn retain_chats(&mut self, keep: impl Fn(&str) -> bool) {
        self.chats.retain(|id, _| keep(id));
    }
}

#[derive(Clone)]
pub struct DocHost {
    inner: Arc<DocHostInner>,
}

/// How a taken queue row reaches the agent.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum QueueSend {
    /// Nothing is running: start a turn with it.
    NextTurn,
    /// Something is running and can take input mid-turn: steer it in.
    Steer,
    /// The user said now: stop what is running first.
    Interrupt,
}

pub(crate) use mast_doc::queued_message_prompt;

/// Point a bound Chat's request at its validated execution root. A request
/// that also asks for a new worktree is refused: a bound Chat never moves.
pub(crate) fn pin_bound_request(
    chat_id: &str,
    validated: &mast_proto::ValidatedExecution,
    request: &mut mast_proto::RunRequest,
) -> Result<(), EngineError> {
    if request.worktree.is_some() {
        return Err(EngineError::Other(
            crate::execution_scope::rejection_message(&[
                mast_proto::ExecutionValidationError::BoundChatRetarget {
                    chat_id: chat_id.to_owned(),
                    execution_root: validated.execution_root.clone(),
                    requested_path: String::new(),
                },
            ]),
        ));
    }
    request.cwd = validated.execution_root.clone();
    Ok(())
}

pub(crate) fn queue_text_hash(text: &str) -> String {
    format!("{:x}", Sha256::digest(text.as_bytes()))
}

#[derive(Debug, Clone, Serialize)]
#[serde(
    tag = "outcome",
    rename_all = "camelCase",
    rename_all_fields = "camelCase"
)]
pub enum BeginQueueEditOutcome {
    Acquired {
        lease_id: String,
        text: String,
        attachments: Vec<String>,
        base_text_hash: String,
        expires_at_ms: i64,
    },
    Locked {
        owner_device_id: String,
        expires_at_ms: i64,
    },
    Missing,
}

#[derive(Debug, Clone, Serialize)]
#[serde(
    tag = "outcome",
    rename_all = "camelCase",
    rename_all_fields = "camelCase"
)]
pub enum RenewQueueEditOutcome {
    Renewed { expires_at_ms: i64 },
    Lost,
    Missing,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
pub enum FinishQueueEditAction {
    Commit,
    Cancel,
    Discard,
    ReleaseUnchanged,
}

#[derive(Debug, Clone, Serialize)]
#[serde(
    tag = "outcome",
    rename_all = "camelCase",
    rename_all_fields = "camelCase"
)]
pub enum FinishQueueEditOutcome {
    Committed,
    Cancelled,
    Discarded,
    Released,
    Conflict { current_text: String },
    Lost,
    Missing,
}

/// Content and its historical presentation cutoff travel atomically, even
/// when the watch coalesces several backfill and live commits.
#[derive(Clone, Default)]
pub struct TranscriptSnapshot {
    pub entries: Arc<Vec<SessionMessageEntry>>,
    pub replay_baseline: Arc<mast_doc::TranscriptBaseline>,
}

/// One open chat doc: the `SessionDoc`, its change plumbing, and the room client.
/// The text a command delivers to the agent, for the commands that start or
/// steer a turn.
fn entry_prompt(payload: &SessionCommandPayload) -> Option<&str> {
    match payload {
        SessionCommandPayload::Run { request, .. }
        | SessionCommandPayload::RunWithInstructions { request, .. }
        | SessionCommandPayload::AutoMessage { request, .. } => Some(&request.prompt),
        SessionCommandPayload::Steer { prompt, .. } => Some(prompt),
        _ => None,
    }
}

fn command_payload_message_id(payload: &SessionCommandPayload) -> Option<&str> {
    match payload {
        SessionCommandPayload::Run { message_id, .. }
        | SessionCommandPayload::RunWithInstructions { message_id, .. } => Some(message_id),
        SessionCommandPayload::Steer { message_id, .. } => message_id.as_deref(),
        _ => None,
    }
}

/// The id of the transcript entry a Run, Steer or AutoMessage command writes
/// for its own note.
fn note_message_id(entry: &SessionCommandEntry) -> Option<&str> {
    command_payload_message_id(&entry.payload).or(match &entry.payload {
        SessionCommandPayload::AutoMessage { message_id, .. } => Some(message_id.as_str()),
        _ => None,
    })
}

/// Whether `entry` is the Run that replays a chat's last prompt after a
/// restart or a Resume. Decided by the command id, never by the replayed text.
fn is_revival_command(entry: &SessionCommandEntry) -> bool {
    entry.id.starts_with(REVIVAL_COMMAND_PREFIX)
}

/// What [`DocHost::forward_queue_to_successor`] decided about a chat's queue.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum QueueForward {
    /// No committed successor: the queue is the chat's own.
    NotHandedOff,
    /// Every forwardable message has moved (a held one, if any, was reported).
    Done,
    /// A hand-off still owns the chat; its owner calls again once it settles.
    Held,
    /// A message could not be moved yet; the caller tries again shortly.
    Retry,
}

pub struct ChatDocHandle {
    chat_id: String,
    device_id: String,
    doc: Arc<SessionDoc>,
    messages_tx: watch::Sender<TranscriptSnapshot>,
    /// Serialize historical imports with publication so an async doc-change
    /// task cannot publish recovered content before its presentation cutoff.
    transcript_import: Mutex<()>,
    transcript_history: Arc<Mutex<crate::transcript_history::TranscriptHistory>>,
    /// Pending-message queue watch (WatchQueue). Cheap to rebuild — a handful
    /// of short rows — so unlike the transcript mirror it publishes on every
    /// change without a dirty flag.
    queue_tx: watch::Sender<Vec<QueuedMessage>>,
    /// Sends the host refused with a typed instruction-delivery outcome that
    /// still need the user (`rejectedSends` on WatchQueue frames).
    rejected_tx: watch::Sender<Vec<mast_proto::InstructionRejectedSend>>,
    /// Serializes everything that TAKES from the queue. Both the doc-change
    /// task and the turn-end status watcher call `drain_queue`, and nothing
    /// keeps those two apart: without this they interleave across the
    /// `dispatch` await, each taking a different head and each sending, so a
    /// queue meant to release one message releases all of them.
    ///
    /// It also covers the gap a send-now's interrupt opens — between stopping
    /// the turn and starting its own the chat reads Idle, and an idle chat with
    /// a queue is exactly what the flush drains.
    pub(crate) drain_lock: tokio::sync::Mutex<()>,
    /// Serialize command and queue admission with the final archive check.
    pub(crate) work_ingress: Mutex<()>,
    relayed_work: AtomicUsize,
    /// Serializes "Absorb into main chat" on a side chat, so one marker is
    /// read and advanced per absorb.
    pub(crate) absorb_lock: tokio::sync::Mutex<()>,
    /// An explicit user interrupt freezes automatic queue delivery. The next
    /// explicit prompt or queue send resumes it; incidental doc/status changes
    /// must not turn Cancel into "send the next row".
    pub(crate) queue_paused: AtomicBool,
    /// A retry of a hand-off queue forward is already waiting on this chat.
    forward_retry_armed: AtomicBool,
    /// Failed forwards in a row (the retry delay grows with it).
    forward_failures: AtomicUsize,
    delivery_lock: tokio::sync::Mutex<()>,
    #[cfg(debug_assertions)]
    paused_drain_tx: watch::Sender<u64>,
    /// True when the doc changed while nobody watched: the mirror rebuild is
    /// deferred to the next `watch_messages` attach instead of paid per commit.
    mirror_dirty: AtomicBool,
    /// Epoch ms of the last open/watch touch — the LRU eviction key.
    last_access: AtomicI64,
    /// Last known snapshot blob size — the eviction budget estimate's input.
    snapshot_bytes: AtomicUsize,
    /// The sync generation this handle was BUILT for (1 = legacy s2,
    /// 2 = chat2). Gen-1 handles no longer join any room (the s2 client is
    /// gone); they serve the local fat doc read-only until the host's seed
    /// flips the chat to chat2. The staleness checks compare this against
    /// the registry — inferring mode from `chat2_local_sub` misread
    /// edge-less chat2 handles (no subscription is ever installed offline)
    /// as stale s2 and retired them on every open, dropping the doc out
    /// from under live runs.
    room_gen: u32,
    /// A threshold checkpoint POST is in flight (review H1: the quiesce
    /// tick must not stack concurrent full-snapshot uploads).
    checkpointing: Arc<AtomicBool>,
    /// Set when a chat2 seed replaced this handle's lineage on disk: every
    /// further snapshot save from this handle is a stale FAT doc that would
    /// clobber the thin one — retired handles never persist again (unless no
    /// thin lineage exists on disk at all; `save_snapshot` double-checks, so
    /// a doc that was never seeded can't lose its only copy).
    retired: AtomicBool,
    /// chat2 relay client (docs/chat2-sync.md C3) — populated once the
    /// registry names roomGen 2 for this chat and the join resolves.
    chat2: Mutex<Option<mast_sync::ChatClient>>,
    pub(crate) persistence: Option<Arc<crate::chat_persistence::ChatPersistence>>,
    /// Local commits made before the relay connects (the dial can take up
    /// to a minute; offline, forever): buffered here by the subscription
    /// below and drained into the client on join (review B3 — a user
    /// message typed during the dial must not silently never sync).
    chat2_pending_local: Mutex<Vec<(String, Vec<u8>)>>,
    publication_failed: AtomicBool,
    /// Local-update feed into the chat2 client (drop = unsubscribe).
    chat2_local_sub: Mutex<Option<loro::Subscription>>,
    /// Doc subscription (drop = unsubscribe) — bumps the change watch on every commit.
    _sub: loro::Subscription,
}

struct RelayedWork<'a>(&'a AtomicUsize);

impl Drop for RelayedWork<'_> {
    fn drop(&mut self) {
        self.0.fetch_sub(1, Ordering::AcqRel);
    }
}

/// The entry with its turn origin forced to agent-led, when it must be: a
/// command another chat sent (`source_chat_id`) or an automatic message. `None`
/// when the entry already says what it is.
pub(crate) fn agent_led_entry(entry: &SessionCommandEntry) -> Option<Box<SessionCommandEntry>> {
    let from_agent = entry.source_chat_id.is_some();
    if let SessionCommandPayload::RespondInput { origin, .. } = &entry.payload {
        if !from_agent || origin.is_agent() {
            return None;
        }
        let mut owned = entry.clone();
        if let SessionCommandPayload::RespondInput { origin, .. } = &mut owned.payload {
            *origin = mast_proto::TurnOrigin::Agent;
        }
        return Some(Box::new(owned));
    }
    let mut owned = entry.clone();
    let requests = match &mut owned.payload {
        SessionCommandPayload::AutoMessage { request, .. } => Some((request, true)),
        SessionCommandPayload::Run { request, .. }
        | SessionCommandPayload::RunWithInstructions { request, .. }
        | SessionCommandPayload::RetryProviderTurn { request, .. } => Some((request, from_agent)),
        _ => None,
    };
    let (request, force) = requests?;
    if !force || request.origin.is_agent() {
        return None;
    }
    request.origin = mast_proto::TurnOrigin::Agent;
    Some(Box::new(owned))
}

/// The origin a Run keeps when it is re-queued (busy turn, revision change):
/// its request's, except that a command another chat sent is agent-led.
pub(crate) fn queued_origin(entry: &SessionCommandEntry, request: &mast_proto::RunRequest) -> mast_proto::TurnOrigin {
    if entry.source_chat_id.is_some() {
        mast_proto::TurnOrigin::Agent
    } else {
        request.origin
    }
}

impl ChatDocHandle {
    /// Hold the queue drain for deterministic integration tests.
    #[cfg(debug_assertions)]
    #[doc(hidden)]
    pub async fn test_queue_drain_guard(&self) -> tokio::sync::MutexGuard<'_, ()> {
        self.drain_lock.lock().await
    }
    /// Hold automatic prompt selection while a test changes the session.
    #[cfg(debug_assertions)]
    #[doc(hidden)]
    pub async fn test_delivery_guard(&self) -> tokio::sync::MutexGuard<'_, ()> {
        self.delivery_lock.lock().await
    }
    /// Observe a drain decision that retained a paused queue.
    #[cfg(debug_assertions)]
    #[doc(hidden)]
    pub fn test_paused_drain_observer(&self) -> watch::Receiver<u64> {
        self.paused_drain_tx.subscribe()
    }

    pub fn chat_id(&self) -> &str {
        &self.chat_id
    }

    pub fn doc(&self) -> &SessionDoc {
        &self.doc
    }

    pub fn doc_arc(&self) -> Arc<SessionDoc> {
        self.doc.clone()
    }

    /// Joined transcript watch — re-sent on every doc change (WatchDocMessages).
    ///
    /// Attach-time refresh: the mirror is only maintained while watched, so a
    /// doc that changed unwatched materializes here, once, instead of on every
    /// commit it sat through in the background.
    pub fn watch_messages(&self) -> watch::Receiver<TranscriptSnapshot> {
        self.touch();
        // Attach is a user signal: verify a quiet room is actually alive
        // (a doc-wedged DO keeps answering pings while delivering nothing,
        // and the background probe cadence can be hours out). Coalescing
        // no-op on a healthy or recently-active room.
        if let Some(chat2) = lock(&self.chat2).as_ref() {
            chat2.probe();
        }
        // Subscribe BEFORE the dirty check: a commit racing this attach then
        // sees a live receiver and publishes, instead of re-marking dirty
        // after our refresh and leaving the new watcher a cleared mirror.
        let _import = lock(&self.transcript_import);
        let rx = {
            if self.messages_tx.receiver_count() == 0 {
                // A new viewing session must not inherit the former viewer's
                // live-part protection, even if no commit happened while away.
                *lock(&self.transcript_history) = Default::default();
            }
            self.messages_tx.subscribe()
        };
        if self.mirror_dirty.load(Ordering::Acquire) {
            self.publish_messages_locked();
        }
        rx
    }

    #[cfg(test)]
    pub(crate) fn message_watcher_count(&self) -> usize {
        self.messages_tx.receiver_count()
    }

    /// Queue watch — the composer's held messages, re-sent on every doc change.
    pub fn watch_queue(&self) -> watch::Receiver<Vec<QueuedMessage>> {
        self.touch();
        let rx = self.queue_tx.subscribe();
        self.publish_queue();
        rx
    }

    /// Refused-send watch (WatchQueue `rejectedSends`), re-sent on change.
    pub fn watch_rejected_sends(
        &self,
    ) -> watch::Receiver<Vec<mast_proto::InstructionRejectedSend>> {
        self.touch();
        let rx = self.rejected_tx.subscribe();
        self.publish_rejected_sends();
        rx
    }

    fn publish_rejected_sends(&self) {
        let rejected = rejected_sends(&self.doc, now_ms());
        self.rejected_tx.send_if_modified(|slot| {
            if *slot == rejected {
                false
            } else {
                *slot = rejected;
                true
            }
        });
    }

    pub(crate) fn publish_queue(&self) {
        match self.doc.read_queue() {
            Ok(items) => {
                self.queue_tx.send_if_modified(|slot| {
                    if *slot == items {
                        false
                    } else {
                        *slot = items;
                        true
                    }
                });
            }
            Err(err) => {
                tracing::warn!(chat = %self.chat_id, error = %err, "queue read failed");
            }
        }
    }

    fn touch(&self) {
        self.last_access.store(now_ms(), Ordering::Relaxed);
    }

    pub fn connected(&self) -> bool {
        lock(&self.chat2).is_some()
    }

    /// Write a complete user message entry, idempotent by id (the client-minted message
    /// id — a re-executed command or optimistic echo never duplicates the entry).
    pub fn write_user_message(
        &self,
        message_id: &str,
        text: &str,
        created_at: i64,
    ) -> Result<(), DocError> {
        if self.doc.read_entries()?.iter().any(|e| e.id == message_id) {
            return Ok(());
        }
        self.doc.push_message(&SessionMessageEntry {
            id: message_id.to_string(),
            role: MessageRole::User,
            parts: vec![MessagePart::Text {
                id: "t0".into(),
                text: text.to_string(),
            }],
            created_at,
            device_id: self.device_id.clone(),
            status: Some(MessageStatus::Complete),
            continuation_of: None,
        })
    }

    /// Add a visible system notice without creating a user turn.
    pub(crate) fn write_system_notice(&self, message_id: &str, text: &str, created_at: i64) -> Result<(), DocError> {
        if self.doc.read_entries()?.iter().any(|entry| entry.id == message_id) {
            return Ok(());
        }
        self.doc.push_message(&self.system_notice_entry(message_id, text, created_at))
    }

    fn system_notice_entry(&self, message_id: &str, text: &str, created_at: i64) -> SessionMessageEntry {
        SessionMessageEntry {
            id: message_id.to_owned(),
            role: MessageRole::System,
            parts: vec![MessagePart::Text { id: "t0".into(), text: text.to_owned() }],
            created_at,
            device_id: self.device_id.clone(),
            status: Some(MessageStatus::Complete),
            continuation_of: None,
        }
    }

    fn note_quota_hold(&self, attempt_id: &str, reason: &str) {
        let notice = format!("provider-quota-hold:{attempt_id}");
        if let Err(error) = self.write_system_notice(&notice, reason, now_ms()) {
            tracing::warn!(chat = %self.chat_id, %error, "could not record quota hold notice");
        }
    }

    /// Recovery sweep: stamp this device's abandoned `streaming` entries `aborted`, appending
    /// `note` as a visible error part so the transcript says WHY the turn
    /// ended (zeron folded "Run interrupted by backend restart" the same
    /// way). Returns the stamped entries' `(id, created_at)` — recovery uses
    /// them for the resume-freshness check.
    pub fn mark_abandoned_streams(&self, note: &str) -> Result<Vec<(String, i64)>, DocError> {
        let mut stamped = Vec::new();
        for entry in self.doc.read_entries()? {
            if entry.role == MessageRole::Assistant
                && entry.status == Some(MessageStatus::Streaming)
                && entry.device_id == self.device_id
                && self
                    .doc
                    .set_message_status(&entry.id, MessageStatus::Aborted)?
            {
                let part_id = format!("{}-recovery", entry.id);
                if let Err(err) = self.doc.append_error_part(&entry.id, &part_id, note) {
                    tracing::warn!(chat = %self.chat_id, error = %err, "recovery note append failed");
                }
                stamped.push((entry.id.clone(), entry.created_at));
            }
        }
        if !stamped.is_empty() {
            self.publish_messages();
        }
        Ok(stamped)
    }

    fn publish_messages(&self) {
        let _import = lock(&self.transcript_import);
        self.publish_messages_locked();
    }

    // Caller holds transcript_import, shared with attach and mirror clearing.
    fn publish_messages_locked(&self) {
        self.mirror_dirty.store(false, Ordering::Release);
        match self.doc.read_entries() {
            Ok(entries) => {
                let replay_baseline =
                    lock(&self.transcript_history).snapshot(self.doc.doc(), &entries);
                let joined = join_continuation_entries(entries);
                // send_replace: update the watch even with no subscribers yet, so a
                // late subscriber's first borrow sees the current transcript.
                self.messages_tx.send_replace(TranscriptSnapshot {
                    entries: Arc::new(joined),
                    replay_baseline: replay_baseline.clone(),
                });
            }
            Err(err) => {
                tracing::warn!(chat = %self.chat_id, error = %err, "transcript read failed");
            }
        }
    }

    fn admit_relayed_work(&self) -> RelayedWork<'_> {
        let _ingress = lock(&self.work_ingress);
        self.relayed_work.fetch_add(1, Ordering::AcqRel);
        RelayedWork(&self.relayed_work)
    }

    pub(crate) fn has_relayed_work(&self) -> bool {
        self.relayed_work.load(Ordering::Acquire) != 0
    }

    pub(crate) fn import_transcript<T>(&self, import: impl FnOnce() -> T) -> T {
        let _ingress = lock(&self.work_ingress);
        let _guard = lock(&self.transcript_import);
        import()
    }

    /// Per-commit publish path: unwatched docs just mark the mirror dirty —
    /// rebuilding a full transcript nobody reads was a per-tick cost on every
    /// open doc (and kept a second transcript copy hot).
    fn publish_messages_if_watched(&self) {
        // Serialize the receiver check AND clear with attach. Otherwise an
        // unwatched worker can clear the mirror after a new watcher rebuilt it.
        let _import = lock(&self.transcript_import);
        if self.messages_tx.receiver_count() == 0 {
            self.mirror_dirty.store(true, Ordering::Release);
            // Shrink the stale mirror: watch_messages rebuilds on attach.
            self.messages_tx.send_replace(TranscriptSnapshot::default());
            *lock(&self.transcript_history) = Default::default();
        } else {
            self.publish_messages_locked();
        }
    }

    /// Rough resident cost for the LRU budget.
    fn resident_estimate(&self) -> usize {
        let bytes = self
            .snapshot_bytes
            .load(Ordering::Relaxed)
            .max(self.persistence.as_ref().map_or(0, |p| p.snapshot_bytes()));
        (bytes * RESIDENT_BYTES_PER_SNAPSHOT_BYTE).max(DOC_RESIDENT_FLOOR_BYTES)
    }
}

/// Which unreadable queue delivery claims were already warned about, per chat.
/// Bounded by the live unreadable claims: [`Self::newly_reported`] drops a
/// chat's entries for claims that are gone, so a settled or removed claim is
/// forgotten while a claim that is still there is never reported twice.
#[derive(Default)]
struct UnreadableClaimReports {
    by_chat: HashMap<String, HashSet<String>>,
}

impl UnreadableClaimReports {
    /// The ids in `current` (this chat's live unreadable claims) not yet
    /// reported, now marked reported; everything else for the chat is pruned.
    fn newly_reported(&mut self, chat: &str, current: &[String]) -> Vec<String> {
        if current.is_empty() {
            self.by_chat.remove(chat);
            return Vec::new();
        }
        let seen = self.by_chat.entry(chat.to_owned()).or_default();
        seen.retain(|id| current.contains(id));
        current.iter().filter(|id| seen.insert((*id).clone())).cloned().collect()
    }

    #[cfg(test)]
    fn tracked(&self) -> usize {
        self.by_chat.values().map(HashSet::len).sum()
    }
}

#[cfg(test)]
mod unreadable_claim_report_tests {
    use super::UnreadableClaimReports;

    fn ids(list: &[&str]) -> Vec<String> {
        list.iter().map(|id| id.to_string()).collect()
    }

    #[test]
    fn a_live_claim_is_reported_once_however_many_passes_see_it() {
        let mut reports = UnreadableClaimReports::default();
        assert_eq!(reports.newly_reported("c", &ids(&["a", "b"])), ids(&["a", "b"]));
        for _ in 0..5 {
            assert!(reports.newly_reported("c", &ids(&["a", "b"])).is_empty());
        }
        assert_eq!(reports.newly_reported("c", &ids(&["a", "b", "z"])), ids(&["z"]), "a new claim is reported");
        assert!(reports.newly_reported("c", &ids(&["a", "b", "z"])).is_empty());
    }

    #[test]
    fn settled_claims_are_pruned_and_other_chats_are_independent() {
        let mut reports = UnreadableClaimReports::default();
        reports.newly_reported("c1", &ids(&["a", "b"]));
        reports.newly_reported("c2", &ids(&["a"]));
        assert_eq!(reports.tracked(), 3);
        // "b" is gone from c1; "a" stays live and is not reported again.
        assert!(reports.newly_reported("c1", &ids(&["a"])).is_empty());
        assert_eq!(reports.tracked(), 2);
        // A chat with no unreadable claims drops out entirely.
        assert!(reports.newly_reported("c1", &[]).is_empty());
        assert_eq!(reports.tracked(), 1);
        // A claim that went away and came back is a new record: reported again.
        assert_eq!(reports.newly_reported("c1", &ids(&["a"])), ids(&["a"]));
        // c2 was untouched throughout.
        assert!(reports.newly_reported("c2", &ids(&["a"])).is_empty());
    }
}

/// Resolution of a command held for quota when the user pressed Stop.
const STOPPED_WHILE_HELD: &str = "Stopped while held for quota";
const STOP_HOLD_RETRIES: usize = 40;
const STOP_HOLD_RETRY_DELAY: std::time::Duration = std::time::Duration::from_millis(25);

impl DocHost {
    pub(crate) fn quota_store(&self) -> Arc<DocsStore> {
        self.inner.store.clone()
    }

    /// A held attempt is only a promise to retry its command or queued message.
    /// Drop it when that is gone: the command resolved, was cancelled or
    /// replaced, or the chat was archived or left this host.
    fn discard_quota_hold(&self, attempt_id: &str) {
        if let Err(error) = self.inner.store.discard_quota_hold(attempt_id) {
            tracing::warn!(attempt = %attempt_id, %error, "could not drop a finished quota hold");
        }
    }

    /// Cancel the held turns of `chat_id` with `reason` (see
    /// [`Self::cancel_quota_holds`]). `None` when the chat cannot be opened
    /// or a held command is being retried right now.
    pub(crate) fn cancel_chat_quota_holds(&self, chat_id: &str, reason: &str) -> Option<usize> {
        let handle = self.open(chat_id).ok()?;
        self.cancel_quota_holds(&handle, reason)
    }

    /// Cancel the chat's turns held for quota: on Stop (C15), or when a held
    /// worker moves to a successor. A held command is marked processed, then
    /// rejected with `reason`, so no later drain or restart runs it. A held
    /// queue row stays in the queue, which is paused, so a fresh reading does
    /// not send it. Returns how many held commands were cancelled, or `None`
    /// when one is being retried right now and was left alone.
    pub(crate) fn cancel_quota_holds(&self, handle: &ChatDocHandle, reason: &str) -> Option<usize> {
        let held: HashSet<String> = match self.inner.store.quota_held_attempts() {
            Ok(held) => held.into_iter().filter(|(_, chat)| *chat == handle.chat_id).map(|(id, _)| id).collect(),
            Err(error) => {
                tracing::warn!(chat = %handle.chat_id, %error, "could not read quota holds to cancel");
                return None;
            }
        };
        if held.is_empty() {
            return Some(0);
        }
        let mut cancelled = 0;
        let mut busy = false;
        for command in handle.doc.read_commands().unwrap_or_default() {
            if command.status != SessionCommandStatus::Pending || !held.contains(&command.id) {
                continue;
            }
            // A drain is claiming it again right now; whatever that decides
            // stands, and the caller may try again.
            if lock(&self.inner.executing).contains(&command.id) {
                busy = true;
                continue;
            }
            // Processed first: a crash before the rejection leaves a dead
            // command the sweep terminalizes, never one that runs.
            if let Err(error) = self.inner.store.mark_processed(&command.id) {
                tracing::warn!(chat = %handle.chat_id, %error, "could not cancel a held command");
                continue;
            }
            self.resolve_command(handle, &command.id, SessionCommandStatus::Rejected, Some(reason));
            cancelled += 1;
        }
        if held.iter().any(|id| handle.doc.has_queued_id(id)) {
            handle.queue_paused.store(true, Ordering::Release);
        }
        for id in &held {
            if !lock(&self.inner.executing).contains(id) {
                self.discard_quota_hold(id);
            }
        }
        (!busy).then_some(cancelled)
    }

    /// Stop's half of C15: cancel the chat's held turns. Another drain may be
    /// re-claiming one right now; wait for that claim to settle (it is
    /// brief), and if it was admitted after all, interrupt the turn it
    /// started, so a Stop never leaves a held turn to run later.
    async fn stop_quota_holds(&self, sessions: &SessionsEngine, handle: &Arc<ChatDocHandle>) {
        for _ in 0..STOP_HOLD_RETRIES {
            if self.cancel_quota_holds(handle, STOPPED_WHILE_HELD).is_some() {
                return;
            }
            tokio::time::sleep(STOP_HOLD_RETRY_DELAY).await;
            if sessions.turn_in_flight(&handle.chat_id)
                && let Err(error) = self.interrupt_and_pause_queue(sessions, handle).await
            {
                tracing::warn!(chat = %handle.chat_id, %error, "could not stop a held turn that started");
            }
        }
        tracing::warn!(chat = %handle.chat_id, "a held turn was still being claimed when Stop gave up");
    }

    /// Record a gated command that is about to be delivered without a quota
    /// claim (a mid-turn steer, a live input answer). Nothing else marks it, so
    /// it must be processed before it is sent or a crash would replay it.
    pub(crate) fn mark_gated_processed(&self, command_id: &str) -> Result<(), EngineError> {
        self.inner.store.mark_processed(command_id)?;
        Ok(())
    }

    /// Drop held attempts that can no longer be retried. Blocking.
    pub(crate) fn discard_stale_quota_holds(&self) {
        let Ok(held) = self.inner.store.quota_held_attempts() else {
            return;
        };
        let mut chats: HashMap<String, Vec<String>> = HashMap::new();
        for (attempt_id, chat_id) in held {
            chats.entry(chat_id).or_default().push(attempt_id);
        }
        for (chat_id, attempts) in chats {
            let archived = self
                .workspace()
                .and_then(|workspace| workspace.chat(&chat_id).ok().flatten())
                .is_some_and(|chat| chat.archived);
            if archived || !self.is_host(&chat_id) {
                if let Err(error) = self.inner.store.discard_quota_holds_for_chat(&chat_id) {
                    tracing::warn!(chat = %chat_id, %error, "could not drop an archived chat's quota holds");
                }
                continue;
            }
            let Ok(commands) = self
                .open(&chat_id)
                .and_then(|handle| Ok(handle.doc.read_commands()?))
            else {
                continue;
            };
            for command in commands {
                if command.status != SessionCommandStatus::Pending && attempts.contains(&command.id)
                {
                    self.discard_quota_hold(&command.id);
                }
            }
        }
    }

    /// The quota service outlives individual RPC surfaces. Keep only a weak
    /// host reference so a retired engine can drop its graph.
    pub(crate) fn quota_waker(&self) -> crate::quota_probes::WakeHeld {
        let host = Arc::downgrade(&self.inner);
        Arc::new(move |provider| {
            let Some(inner) = host.upgrade() else { return };
            let host = Self { inner };
            host.discard_stale_quota_holds();
            let Ok(chats) = host.inner.store.quota_held_chats(provider) else { return };
            for chat_id in chats {
                let draining = host.clone();
                host.spawn_worker(async move {
                    if draining.is_host(&chat_id)
                        && let Ok(handle) = draining.open(&chat_id)
                    {
                        draining.drain_commands(&handle).await;
                        draining.drain_queue_with(&handle, true).await;
                    }
                });
            }
        })
    }

    pub fn new(store: Arc<DocsStore>, config: DocHostConfig) -> Self {
        Self {
            inner: Arc::new(DocHostInner {
                store,
                config,
                event_turns: Arc::new(crate::orchestrator_wakes::EventTurns::default()),
                sessions: Mutex::new(None),
                workspace: OnceLock::new(),
                repos: OnceLock::new(),
                execution_scope: OnceLock::new(),
                project_action_runtime: OnceLock::new(),
                shutdown: CancellationToken::new(),
                edge_disconnected: AtomicBool::new(false),
                tasks: TaskTracker::new(),
                handles: Mutex::new(HashMap::new()),
                evicting: Mutex::new(HashMap::new()),
                queue_hints: Mutex::new(HashMap::new()),
                forward_waiters: Mutex::new(HashMap::new()),
                side_absorbs: Mutex::new(HashMap::new()),
                opening: Mutex::new(()),
                seeding: Mutex::new(HashSet::new()),
                seed_waiting: Mutex::new(HashSet::new()),
                drain_waiting: Mutex::new(HashSet::new()),
                uploads: OnceLock::new(),
                connectivity: OnceLock::new(),
                connectivity_started: AtomicBool::new(false),
                transfers: watch::channel(Vec::new()).0,
                connectivity_grace: Mutex::new(DegradeGrace::default()),
                executing: Mutex::new(HashSet::new()),
                first_dispatch_holds: Mutex::new(HashMap::new()),
                stopping: Mutex::new(HashSet::new()),
                first_turn_retries: Mutex::new(HashSet::new()),
                links: OnceLock::new(),
                instruction_registry: Mutex::new(None),
                revision_wait: Mutex::new(RevisionWait::default()),
                revision_wait_started: Mutex::new(HashMap::new()),
                http: reqwest::Client::builder()
                    .connect_timeout(std::time::Duration::from_secs(15))
                    .read_timeout(std::time::Duration::from_secs(30))
                    .timeout(std::time::Duration::from_secs(30))
                    .build()
                    .unwrap_or_else(|_| reqwest::Client::new()),
            }),
        }
    }

    /// Every background task rides the tracker, raced against the shutdown
    /// token: the loops' own exits stay authoritative in normal operation;
    /// the token is the retirement override.
    pub(crate) fn spawn_worker(&self, fut: impl std::future::Future<Output = ()> + Send + 'static) {
        let cancel = self.inner.shutdown.clone();
        self.inner.tasks.spawn(async move {
            tokio::select! {
                _ = cancel.cancelled() => {}
                _ = fut => {}
            }
        });
    }

    /// `spawn_worker` for sites that pre-resolve a runtime handle (callers
    /// reachable from bare sync contexts, where `tasks.spawn` would panic).
    fn spawn_worker_on(
        &self,
        runtime: &tokio::runtime::Handle,
        fut: impl std::future::Future<Output = ()> + Send + 'static,
    ) {
        let cancel = self.inner.shutdown.clone();
        self.inner.tasks.spawn_on(
            async move {
                tokio::select! {
                    _ = cancel.cancelled() => {}
                    _ = fut => {}
                }
            },
            runtime,
        );
    }

    /// The sessions engine, once wired. `None` before assembly or after
    /// `shutdown_workers` — callers treat both as "executor unavailable".
    pub(crate) fn side_absorbs(
        &self,
    ) -> std::sync::MutexGuard<'_, HashMap<String, crate::side_chat::PendingAbsorb>> {
        lock(&self.inner.side_absorbs)
    }

    /// The chat's handle if its doc is already open (never opens one).
    pub(crate) fn loaded(&self, chat_id: &str) -> Option<Arc<ChatDocHandle>> {
        lock(&self.inner.handles).get(chat_id).cloned()
    }

    /// Whether this host holds an open handle for the chat's doc.
    pub fn is_open(&self, chat_id: &str) -> bool {
        lock(&self.inner.handles).contains_key(chat_id)
    }

    pub(crate) fn sessions(&self) -> Option<SessionsEngine> {
        lock(&self.inner.sessions).clone()
    }

    /// Wire the sessions engine (engine assembly; see `SessionsEngine::set_doc_host`).
    pub fn set_sessions(&self, sessions: SessionsEngine) {
        let statuses = sessions.watch_sessions();
        {
            // First set wins (the OnceLock contract this slot replaced).
            let mut slot = lock(&self.inner.sessions);
            if slot.is_none() {
                *slot = Some(sessions);
            }
        }
        // Commands may already be pending in warm-opened docs.
        let handles: Vec<_> = lock(&self.inner.handles).values().cloned().collect();
        for handle in handles {
            let host = self.clone();
            self.spawn_worker(async move {
                host.drain_commands(&handle).await;
                host.drain_queue(&handle).await;
            });
        }
        self.spawn_queue_flush_watcher(statuses);

        // Run retirement publishes the owner before status wakes the normal
        // drain. A separate retry also handles quiet chats, early startup
        // retries and failed or cancelled attempts.
        let host = self.clone();
        self.spawn_worker(async move {
            let mut retry = tokio::time::interval(std::time::Duration::from_secs(2));
            retry.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
            loop {
                retry.tick().await;
                host.retry_queued_steer_recoveries();
            }
        });
        self.spawn_lru_sweep();
    }

    /// Eviction otherwise runs only inside `open`, and skips docs touched in
    /// the last [`EVICT_MIN_IDLE_MS`]: a burst of opens followed by quiet
    /// left every doc of the burst resident until the next open (bug
    /// daf1a2fd). Sweep on the idle window so the LRU caps hold without one.
    fn spawn_lru_sweep(&self) {
        let host = self.clone();
        self.spawn_worker(async move {
            let period = std::time::Duration::from_millis(EVICT_MIN_IDLE_MS as u64);
            let mut sweep = tokio::time::interval_at(tokio::time::Instant::now() + period, period);
            sweep.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
            loop {
                sweep.tick().await;
                let sweeper = host.clone();
                if let Err(error) = tokio::task::spawn_blocking(move || sweeper.evict_over_budget()).await {
                    tracing::warn!(%error, "doc LRU sweep failed");
                }
            }
        });
    }

    /// The turn-end hook for held messages. Doc changes drive `drain_queue` for
    /// everything else, but a turn ENDING is not a doc change the queue can
    /// see — so watch session status instead and re-drain every warm chat.
    /// `drain_queue` is a cheap no-op for empty queues and busy agents, which
    /// is why this can afford to be indiscriminate.
    fn spawn_queue_flush_watcher(&self, mut statuses: watch::Receiver<Vec<mast_proto::Session>>) {
        let host = self.clone();
        self.spawn_worker(async move {
            while statuses.changed().await.is_ok() {
                let handles: Vec<_> = lock(&host.inner.handles).values().cloned().collect();
                for handle in handles {
                    if host.sessions().is_some_and(|sessions| !sessions.turn_in_flight(&handle.chat_id)) {
                        host.drain_commands(&handle).await;
                    }
                    host.drain_queue(&handle).await;
                }
            }
        });
    }

    /// Retire this host's workers (runtime replacement, e.g. sign-out): cancel
    /// and await every spawned task, drop every open chat handle (ending the
    /// weak-keyed room/join loops and watcher streams), and sever the sessions
    /// back-edge so the replaced engine graph can actually drop. Idempotent.
    pub async fn shutdown_workers(&self) {
        self.inner.shutdown.cancel();
        self.inner.tasks.close();
        self.inner.tasks.wait().await;
        // A worker cancelled while waiting on a queue has left its batch
        // with the engine. Give those batches a final checked flush.
        self.retry_queued_steer_recoveries();
        // Stop room actors before the final snapshot so shutdown does not
        // leave a scheduled debounce behind an already-dropped document.
        let clients: Vec<_> = lock(&self.inner.handles)
            .values()
            .filter_map(|handle| lock(&handle.chat2).take())
            .collect();
        futures::future::join_all(clients.into_iter().map(|client| client.shutdown())).await;
        // Snapshot open docs BEFORE releasing their handles: the handles map
        // holds the only strong doc refs, and an unflushed doc dies with it.
        let host = self.clone();
        if let Err(error) = tokio::task::spawn_blocking(move || host.flush_all()).await {
            tracing::error!(%error, "shutdown snapshot flush failed");
        }
        // Take the map under the lock, drop the handles outside it.
        let handles = std::mem::take(&mut *lock(&self.inner.handles));
        drop(handles);
        lock(&self.inner.seeding).clear();
        lock(&self.inner.seed_waiting).clear();
        lock(&self.inner.sessions).take();
    }

    /// Freeze every open queue before settling live runs during shutdown.
    /// Interrupting a run publishes Idle, which normally wakes the turn-end
    /// queue drainer; without this barrier quitting the host could promote a
    /// queued row in the narrow window before workers are retired.
    pub fn pause_all_queues(&self) {
        let handles: Vec<_> = lock(&self.inner.handles).values().cloned().collect();
        for handle in handles {
            handle.queue_paused.store(true, Ordering::Release);
        }
    }

    /// Test-only retirement sentinel: reports true once the doc-host graph
    /// has actually been freed.
    #[doc(hidden)]
    pub fn retirement_probe(&self) -> Box<dyn Fn() -> bool + Send + Sync> {
        let weak = Arc::downgrade(&self.inner);
        Box::new(move || weak.upgrade().is_none())
    }

    /// Wire the repos engine (engine assembly) — worktree materialization for
    /// Run commands carrying a [`mast_proto::WorktreeSpec`].
    pub fn set_repos(&self, repos: crate::repos::Repos) {
        let _ = self.inner.repos.set(repos);
    }

    /// Wire the execution-scope gate (tests inject a probe; production
    /// builds it lazily from the workspace host and repos). First set wins.
    pub fn set_execution_scope(&self, scope: crate::execution_scope::ExecutionScopeService) {
        let _ = self.inner.execution_scope.set(scope);
    }

    /// The engine's data directory, once the repos engine is wired.
    pub(crate) fn data_dir(&self) -> Option<std::path::PathBuf> {
        self.inner.repos.get().map(|repos| repos.data_dir().to_owned())
    }

    /// The execution-scope gate, once the workspace host and repos exist.
    pub(crate) fn execution_scope(&self) -> Option<&crate::execution_scope::ExecutionScopeService> {
        if let Some(scope) = self.inner.execution_scope.get() {
            return Some(scope);
        }
        let workspace = self.workspace()?.clone();
        let repos = self.inner.repos.get()?.clone();
        Some(
            self.inner.execution_scope.get_or_init(|| {
                crate::execution_scope::ExecutionScopeService::new(workspace, repos)
            }),
        )
    }

    /// The bound execution root of a Chat (its captured binding's
    /// configuration root), `None` for unbound Chats. Cheap registry read;
    /// no validation.
    pub(crate) fn bound_execution_root(&self, chat_id: &str) -> Option<String> {
        self.workspace()?
            .chat_execution_binding(chat_id)
            .map(|binding| binding.resolved.configuration.execution_root)
    }

    /// Whether the Chat has a binding row at all (a malformed row counts:
    /// it is bound-and-invalid, never unbound).
    pub(crate) fn chat_is_bound(&self, chat_id: &str) -> bool {
        self.workspace()
            .is_some_and(|ws| ws.chat_execution_binding_state(chat_id).is_bound())
    }

    /// The dispatch-time execution gate (contract 6.3, discoveries 11):
    /// `Ok(None)` for an unbound Chat (today's behavior applies unchanged),
    /// `Ok(Some(validated))` for a bound Chat whose binding validates on
    /// this device (run with `cwd = validated.execution_root`), else an
    /// `execution-scope:<code>: …` rejection. Never falls back.
    pub(crate) async fn validate_bound_dispatch(
        &self,
        chat_id: &str,
    ) -> Result<Option<mast_proto::ValidatedExecution>, EngineError> {
        if !self.chat_is_bound(chat_id) {
            return Ok(None);
        }
        let Some(scope) = self.execution_scope() else {
            return Err(EngineError::Other(
                crate::execution_scope::rejection_message(&[
                    mast_proto::ExecutionValidationError::ConfigInvalid {
                        reason: "execution validation is not available on this host".into(),
                    },
                ]),
            ));
        };
        scope
            .validate_for_dispatch(chat_id, mast_proto::ExecutionHostCapabilities::default())
            .await
            .map_err(|errors| {
                EngineError::Other(crate::execution_scope::rejection_message(&errors))
            })
    }

    pub fn set_project_action_runtime(
        &self,
        project_actions: ProjectActionsStore,
        terminals: Terminals,
    ) {
        let _ = self
            .inner
            .project_action_runtime
            .set((project_actions, terminals));
    }

    /// Wire the uploads store (engine assembly) — `pending://` ref resolution
    /// and the transfer-read jail.
    pub fn set_uploads(&self, uploads: crate::uploads::Uploads) {
        let _ = self.inner.uploads.set(uploads);
    }

    /// Wire the peer-link cache (engine assembly, edge runtimes only) — the
    /// transport for queued attachment transfers to a remote host.
    pub fn set_links(&self, links: Arc<mast_rpc::LinkCache>) {
        let _ = self.inner.links.set(links);
    }

    /// Re-evaluate every open chat's command queue NOW. Called after an
    /// upload commit lands bytes on this device: a Run deferred on those
    /// bytes (`pending://` refs not yet on disk) becomes executable the
    /// moment its transfer completes — event-driven, not timer luck.
    pub fn kick_drains(&self) {
        let handles: Vec<Arc<ChatDocHandle>> =
            lock(&self.inner.handles).values().cloned().collect();
        for handle in handles {
            let host = self.clone();
            self.spawn_worker(async move { host.drain_commands(&handle).await });
        }
    }

    /// Wire the workspace host (engine assembly) — the source of chat-ownership rows.
    pub fn set_workspace(&self, workspace: WorkspaceHost) {
        let chats = workspace.watch_chats();
        if self.inner.workspace.set(workspace).is_ok() {
            self.spawn_cutover_watcher(chats);
            if let Some(workspace) = self.workspace() {
                self.spawn_unarchive_watcher(workspace.watch_chats());
            }
            self.spawn_migration_sweep();
            self.spawn_handoff_queue_sweep();
        }
    }

    /// Host migration sweep: proactively seed this device's own s2 chats
    /// onto chat2, one per tick. The lazy open()-triggered seed could never
    /// fire in real usage — idle chats are never opened, a headless host's
    /// only opens are nudges (which arrive exactly when a run starts), and
    /// viewing a chat used to pin it. Every safety gate stays (s2 room
    /// joined, 2s frontier quiet, no live writer, no pending commands,
    /// frontier seal at the flip) — only the trigger changes: the host owns
    /// migrating its chats. Aborted seeds retry after a gap; a migrated
    /// fleet makes the tick a cheap no-op scan.
    fn spawn_migration_sweep(&self) {
        const TICK: std::time::Duration = std::time::Duration::from_secs(30);
        const RETRY_GAP_MS: i64 = 10 * 60 * 1000;
        let host = self.clone();
        self.spawn_worker(async move {
            let mut attempted: HashMap<String, i64> = HashMap::new();
            loop {
                tokio::time::sleep(TICK).await;
                let Some(edge) = host.inner.config.edge.clone() else {
                    return; // edge-less engine: nothing to migrate onto
                };
                let Some(ws) = host.workspace() else { continue };
                let chats: Vec<mast_proto::Chat> = ws.watch_chats().borrow().clone();
                let device = host.inner.config.device_id.clone();
                let now = now_ms();
                let candidate = chats.into_iter().find(|c| {
                    c.device_id == device
                        && c.room_gen.unwrap_or(1) < 2
                        && !attempted
                            .get(&c.id)
                            .is_some_and(|t| now - *t <= RETRY_GAP_MS)
                });
                let Some(chat) = candidate else { continue };
                attempted.insert(chat.id.clone(), now);
                // A cached (warm) handle never re-enters open()'s build path,
                // so arm the quiet-waiter directly; a cold chat opens, which
                // arms it on the way up.
                let cached = lock(&host.inner.handles).get(&chat.id).cloned();
                match cached {
                    Some(handle) => {
                        if handle.room_gen < 2 && !handle.retired.load(Ordering::Relaxed) {
                            tracing::debug!(chat = %chat.id, "migration sweep: arming seed on warm s2 chat");
                            host.spawn_chat2_seed_when_quiet(edge, &chat.id, &handle);
                        }
                    }
                    None => {
                        tracing::debug!(chat = %chat.id, "migration sweep: opening cold s2 chat to seed");
                        if let Err(err) = host.open(&chat.id) {
                            tracing::warn!(chat = %chat.id, error = %err, "migration sweep open failed");
                        }
                    }
                }
            }
        });
    }

    /// Live cutover convergence: when a registry chat row flips to roomGen 2
    /// while this device holds an s2-mode handle, retire it NOW — a viewer
    /// watching the chat at flip time otherwise stays frozen on the dead s2
    /// room until they happen to reopen (the host writes only to chat2 from
    /// the flip on). Dropping the handle ends the watch streams cleanly; the
    /// UI's transcript/standing watches resubscribe and the fresh open takes
    /// the chat2 adopt path. A handle with a LIVE local writer (a running
    /// turn's doc ref) is left alone — the host never flips mid-run, and a
    /// racing writer must never lose its doc out from under it.
    /// Drain a chat when it is un-archived: worker work issued before an
    /// explicit archive waited for this (see `explicit_archive_time`).
    fn spawn_unarchive_watcher(&self, mut chats: watch::Receiver<Vec<mast_proto::Chat>>) {
        let host = self.clone();
        let archived_ids = |chats: &[mast_proto::Chat]| -> HashSet<String> {
            chats.iter().filter(|c| c.archived).map(|c| c.id.clone()).collect()
        };
        let mut archived = archived_ids(chats.borrow_and_update().as_slice());
        self.spawn_worker(async move {
            loop {
                if chats.changed().await.is_err() {
                    return; // workspace host gone (shutdown)
                }
                let now = archived_ids(chats.borrow_and_update().as_slice());
                let restored: Vec<Arc<ChatDocHandle>> = {
                    let handles = lock(&host.inner.handles);
                    archived
                        .difference(&now)
                        .filter_map(|chat_id| handles.get(chat_id).cloned())
                        .collect()
                };
                archived = now;
                for handle in restored {
                    let drain = host.clone();
                    host.spawn_worker(async move { drain.drain_commands(&handle).await });
                }
            }
        });
    }

    fn spawn_cutover_watcher(&self, mut chats: watch::Receiver<Vec<mast_proto::Chat>>) {
        let host = self.clone();
        self.spawn_worker(async move {
            loop {
                if chats.changed().await.is_err() {
                    return; // workspace host gone (shutdown)
                }
                let flipped: Vec<String> = chats
                    .borrow_and_update()
                    .iter()
                    .filter(|c| c.room_gen.unwrap_or(1) >= 2)
                    .map(|c| c.id.clone())
                    .collect();
                if flipped.is_empty() {
                    continue;
                }
                let mut dropped: Vec<String> = Vec::new();
                let mut stuck_live: Vec<(String, Arc<ChatDocHandle>)> = Vec::new();
                {
                    let mut handles = lock(&host.inner.handles);
                    for chat_id in flipped {
                        let Some(handle) = handles.get(&chat_id) else {
                            continue;
                        };
                        if handle.room_gen >= 2 {
                            continue; // already chat2-mode
                        }
                        let live_writer = Arc::strong_count(&handle.doc) > 1;
                        if live_writer {
                            // A run is writing into this s2 doc while the
                            // registry already says chat2 — the born-gen2
                            // race (this open beat its own CreateChat mint,
                            // 2026-08-11: transcript never reached any other
                            // device). No thin lineage exists on disk yet,
                            // so retiring here would suppress the doc's only
                            // persistence and abort the quiet-seed. Leave it
                            // live; seed once the run quiesces — the seed
                            // posts the chat2 checkpoint, persists the thin
                            // lineage, and retires the handle itself.
                            stuck_live.push((chat_id, handle.clone()));
                            continue;
                        }
                        handle.retired.store(true, Ordering::Relaxed);
                        handles.remove(&chat_id);
                        tracing::info!(chat = %chat_id,
                            "s2 handle dropped on chat2 cutover; watchers resubscribe onto the new room");
                        dropped.push(chat_id);
                    }
                }
                for (chat_id, handle) in stuck_live {
                    if host.is_host(&chat_id)
                        && let Some(edge) = host.inner.config.edge.clone()
                    {
                        host.spawn_chat2_seed_when_quiet(edge, &chat_id, &handle);
                    }
                }
                // Watchers resubscribe on their own — but a NUDGE-opened
                // handle has none, and its s2 room never carried the queued
                // command anyway (the sender pushed to chat2). On a born-
                // chat2 chat the nudge beats the registry row by design
                // (direct HTTP vs room sync), so the first open lands here
                // and dying silently strands the first message until the
                // next nudge — every new remote session's first send sat
                // ~30s+ until the user re-sent (user report). If we host
                // the chat, reopen NOW: the fresh open dials the chat2
                // room and the change-driven drain executes the command.
                for chat_id in dropped {
                    if !host.is_host(&chat_id) {
                        continue;
                    }
                    match host.open(&chat_id) {
                        Ok(_) => tracing::info!(chat = %chat_id,
                            "reopened as chat2 after cutover drop (host, pending work possible)"),
                        Err(err) => tracing::warn!(chat = %chat_id, error = %err,
                            "chat2 reopen after cutover drop failed"),
                    }
                }
            }
        });
    }

    /// The workspace host, once wired (tests may assemble a DocHost without one).
    /// Wire the Work Outline registry seam (engine assembly; the
    /// `WorkspaceHost` implementation). Instruction-bearing work waits (then
    /// fails closed) until this is set.
    pub fn set_instruction_registry(&self, registry: Arc<dyn InstructionRegistry>) {
        *lock(&self.inner.instruction_registry) = Some(registry);
        self.kick_drains();
    }

    pub fn instruction_registry(&self) -> Option<Arc<dyn InstructionRegistry>> {
        lock(&self.inner.instruction_registry).clone()
    }

    /// Tune the bounded wait for not-yet-synced revisions (tests).
    pub fn set_revision_wait(&self, wait: RevisionWait) {
        *lock(&self.inner.revision_wait) = wait;
    }

    fn revision_wait(&self) -> RevisionWait {
        *lock(&self.inner.revision_wait)
    }

    /// Resolve a pinned revision to its verified envelope, waiting (bounded)
    /// while it syncs. Never substitutes another revision.
    pub(crate) async fn resolve_instruction_pin(
        &self,
        pin: &InstructionRevisionPin,
    ) -> Result<InstructionEnvelope, EngineError> {
        let host = self.clone();
        instruction_delivery::resolve_pin_waiting(
            move || host.instruction_registry(),
            pin,
            self.revision_wait(),
        )
        .await
    }

    /// The Chat's selected revision (latest accepted application), if any.
    pub(crate) fn selected_instruction_revision(
        &self,
        chat_id: &str,
    ) -> Option<InstructionRevisionPin> {
        self.instruction_registry()?
            .selected_instruction_revision(chat_id)
    }

    pub fn workspace(&self) -> Option<&WorkspaceHost> {
        self.inner.workspace.get()
    }

    pub fn device_id(&self) -> &str {
        &self.inner.config.device_id
    }

    /// Read-only transcript entries of a chat on THIS device: from the open
    /// handle when there is one (without touching its idle clock), else from
    /// the persisted local snapshot. Never creates a doc, joins a room or
    /// caches a handle; a chat with no local transcript (missing, or hosted on
    /// another device) yields `None`.
    pub fn peek_entries(&self, chat_id: &str) -> Option<Vec<SessionMessageEntry>> {
        let open = lock(&self.inner.handles).get(chat_id).cloned();
        if let Some(handle) = open {
            return handle.doc().read_entries().ok();
        }
        let (bytes, _cursor, _epoch) = self.inner.store.load_snapshot_with_cursor(chat_id).ok()??;
        let raw = loro::LoroDoc::new();
        raw.import(&bytes).ok()?;
        SessionDoc::from_doc(raw).read_entries().ok()
    }

    /// Whether the chat's send queue holds anything, without caching a
    /// handle: from the open (or evicting) handle when there is one, else
    /// from the cached bit for the current snapshot, else by decoding the
    /// snapshot once and caching the bit against its stamp. A missing or
    /// unreadable doc reads as empty, as a failed open did before. May
    /// decode, so call it off the async executor and outside other locks.
    pub fn peek_queue_nonempty(&self, chat_id: &str) -> bool {
        if let Some(cached) = self.cached_queue_nonempty(chat_id) {
            return cached;
        }
        let Ok(Some(stamp)) = self.inner.store.snapshot_stamp(chat_id) else {
            lock(&self.inner.queue_hints).remove(chat_id);
            return false;
        };
        let nonempty = self.decode_queue_nonempty(chat_id);
        lock(&self.inner.queue_hints).insert(chat_id.to_owned(), (stamp, nonempty));
        nonempty
    }

    /// [`Self::peek_queue_nonempty`] without the decode: `None` when the
    /// doc is closed and its snapshot changed since the bit was cached. Costs
    /// a map lookup and, for a closed doc, one small row read.
    pub fn cached_queue_nonempty(&self, chat_id: &str) -> Option<bool> {
        let open = self.loaded(chat_id).or_else(|| lock(&self.inner.evicting).get(chat_id).cloned());
        if let Some(handle) = open {
            return Some(handle.doc().read_queue().is_ok_and(|queue| !queue.is_empty()));
        }
        let stamp = match self.inner.store.snapshot_stamp(chat_id) {
            Ok(Some(stamp)) => stamp,
            Ok(None) => return Some(false),
            Err(_) => return None,
        };
        match lock(&self.inner.queue_hints).get(chat_id) {
            Some((cached, nonempty)) if *cached == stamp => Some(*nonempty),
            _ => None,
        }
    }

    fn decode_queue_nonempty(&self, chat_id: &str) -> bool {
        let Ok(Some((bytes, _cursor, _epoch))) = self.inner.store.load_snapshot_with_cursor(chat_id) else {
            return false;
        };
        let raw = loro::LoroDoc::new();
        if raw.import(&bytes).is_err() {
            return false;
        }
        SessionDoc::from_doc(raw).read_queue().is_ok_and(|queue| !queue.is_empty())
    }

    /// Cache the queue bit of a handle just saved and closed, so the next
    /// peek of its snapshot needs no decode.
    fn remember_queue_hint(&self, handle: &ChatDocHandle) {
        let nonempty = handle.doc().read_queue().is_ok_and(|queue| !queue.is_empty());
        match self.inner.store.snapshot_stamp(&handle.chat_id) {
            Ok(Some(stamp)) => {
                lock(&self.inner.queue_hints).insert(handle.chat_id.clone(), (stamp, nonempty));
            }
            _ => {
                lock(&self.inner.queue_hints).remove(&handle.chat_id);
            }
        }
    }

    /// Open (or return) the chat's doc handle: load the local snapshot (or init fresh),
    /// start the change-driven task, and join the edge room when configured.
    pub fn open(&self, chat_id: &str) -> Result<Arc<ChatDocHandle>, EngineError> {
        // The registry names the sync room generation (docs/chat2-sync.md
        // M2): absent row / absent field = legacy s2. Read it BEFORE the
        // cached-handle check — a cached s2-mode handle for a chat another
        // device has since cut over to chat2 would otherwise serve its frozen
        // fat lineage forever (the host writes only to the chat2 room now;
        // this device's s2 room has gone permanently silent).
        let chat_row = self
            .workspace()
            .and_then(|w| w.chat(chat_id).ok().flatten());
        // A row that EXISTS without `roomGen` is a pre-cutover legacy chat
        // (gen 1). A MISSING row is a chat being born right now: its
        // CreateChat mint (which stamps roomGen 2) is racing this open —
        // the composer attaches the transcript watch before its own mutate
        // lands, and a nudge beats registry sync by design. Defaulting the
        // absent row to 1 minted brand-new s2 rooms post-cutover: the host
        // ran the whole session against a room no other device reads (they
        // follow the row's gen 2 to an empty chat2 room), the run's live doc
        // ref blocked every heal, and the transcript never synced anywhere
        // (2026-08-11).
        let registry_gen = match chat_row.as_ref() {
            Some(row) => row.room_gen.unwrap_or(1),
            None => 2,
        };
        {
            let mut handles = lock(&self.inner.handles);
            if let Some(handle) = handles.get(chat_id) {
                let stale = registry_gen >= 2 && handle.room_gen < 2;
                if (stale || handle.retired.load(Ordering::Relaxed)) && !self.pinned(handle) {
                    // A seed flipped this chat under a cached fat handle
                    // (review B1): drop it so this open converges onto the
                    // thin lineage + chat2 room. Retire only at the drop:
                    // marking a PINNED stale handle retired while it kept
                    // serving suppressed the only persistence a stuck-live
                    // doc had and aborted its quiet-seed (born-gen2 race,
                    // 2026-08-11) — the cutover watcher and the seed itself
                    // own converging pinned handles.
                    handle.retired.store(true, Ordering::Relaxed);
                    handles.remove(chat_id);
                } else {
                    handle.touch();
                    return Ok(handle.clone());
                }
            }
        }
        let opening = lock(&self.inner.opening);
        if let Some(handle) = lock(&self.inner.handles).get(chat_id) {
            handle.touch();
            return Ok(handle.clone());
        }
        // B2/M5 guard: the LOCAL epoch is the second cutover signal. A crash
        // between the thin save and the registry flip (or a not-yet-synced
        // registry) must NOT route an epoch-2 doc back onto s2 — the s2
        // room's fat doc would merge into the unrelated thin lineage and
        // duplicate every message. Local epoch >= 2 forces the chat2 branch
        // and best-effort completes the flip.
        let stored = self.inner.store.load_snapshot_with_cursor(chat_id)?;
        let stored_epoch = stored.as_ref().map(|(_, _, e)| *e).unwrap_or(0);
        let room_gen = if stored_epoch >= crate::chat2_host::CHAT2_DOC_EPOCH {
            if registry_gen < 2
                && let Some(ws) = self.workspace()
            {
                let _ = ws.set_chat_room_gen(chat_id, 2);
                tracing::info!(chat = %chat_id,
                    "completed interrupted chat2 flip (local epoch 2, registry said s2)");
            }
            2
        } else {
            registry_gen
        };
        let deferred_adoption = room_gen >= 2
            && stored_epoch < crate::chat2_host::CHAT2_DOC_EPOCH
            && self.inner.config.edge.is_none()
            && stored.is_some();
        let mut snapshot_len = 0usize;
        let mut chat2_cursor = 0u64;
        let mut requeue_commands: Vec<SessionCommandEntry> = Vec::new();
        let doc = if room_gen >= 2 {
            match stored {
                Some((bytes, cursor, epoch)) if epoch >= crate::chat2_host::CHAT2_DOC_EPOCH => {
                    snapshot_len = bytes.len();
                    chat2_cursor = cursor;
                    let raw = loro::LoroDoc::new();
                    raw.import(&bytes)
                        .map_err(|e| EngineError::Other(format!("snapshot import failed: {e}")))?;
                    SessionDoc::from_doc(raw)
                }
                Some((bytes, _cursor, epoch)) if self.inner.config.edge.is_none() => {
                    // Offline/edge-less: adopting would blank a readable
                    // transcript with no way to catch up (review B4). Keep
                    // the old doc read-only-ish; the adopt runs on the next
                    // online open.
                    tracing::info!(chat = %chat_id, old_epoch = epoch,
                        "chat2 adopt deferred (no edge configured)");
                    snapshot_len = bytes.len();
                    let raw = loro::LoroDoc::new();
                    raw.import(&bytes)
                        .map_err(|e| EngineError::Other(format!("snapshot import failed: {e}")))?;
                    SessionDoc::from_doc(raw)
                }
                Some((bytes, _cursor, epoch)) => {
                    // M3 discard-and-adopt: this device's doc predates the
                    // chat2 lineage. Keep the old snapshot under a suffixed
                    // id for rollback, carry over OUR OWN unresolved
                    // commands, and start fresh — the chat2 catch-up
                    // (checkpoint + rows) repopulates the transcript. This
                    // is the self-repair path: no user action, ever.
                    tracing::info!(chat = %chat_id, old_epoch = epoch,
                        "chat2 adopt: discarding pre-chat2 local doc (rollback copy kept)");
                    let rollback_id = format!("{chat_id}.pre-chat2");
                    // A re-adopt after a mid-catch-up crash reruns this path
                    // with a near-empty doc under `chat_id` — the FIRST
                    // rollback copy is the real transcript; never overwrite
                    // it (review B5).
                    if matches!(self.inner.store.load_snapshot(&rollback_id), Ok(None)) {
                        let _ = self.inner.store.save_snapshot(&rollback_id, &bytes);
                    }
                    if let Ok(raw) = {
                        let old = loro::LoroDoc::new();
                        old.import(&bytes).map(|_| old)
                    } {
                        let old_doc = SessionDoc::from_doc(raw);
                        if let Ok(commands) = old_doc.read_commands() {
                            requeue_commands = commands
                                .into_iter()
                                .filter(|c| {
                                    c.status == SessionCommandStatus::Pending
                                        && c.issued_by == self.inner.config.device_id
                                })
                                .collect();
                        }
                    }
                    SessionDoc::init(chat_id)?
                }
                None => {
                    // Born on chat2 (or a cold reader's first open): stamp
                    // the epoch-2 lineage NOW. Plain snapshot saves preserve
                    // an existing row's epoch but default a NEW row to 0 —
                    // without this stamp, the next open reads "pre-chat2
                    // doc" and the M3 adopt DISCARDS everything written
                    // since (caught by the restart_resume suite: first-turn
                    // transcripts vanished on reopen).
                    let doc = SessionDoc::init(chat_id)?;
                    if let Ok(snapshot) = doc.export_snapshot() {
                        let _ = self.inner.store.save_snapshot_with_cursor(
                            chat_id,
                            &snapshot,
                            0,
                            crate::chat2_host::CHAT2_DOC_EPOCH,
                        );
                    }
                    doc
                }
            }
        } else {
            match stored {
                Some((bytes, _, _)) => {
                    snapshot_len = bytes.len();
                    let raw = loro::LoroDoc::new();
                    raw.import(&bytes)
                        .map_err(|e| EngineError::Other(format!("snapshot import failed: {e}")))?;
                    SessionDoc::from_doc(raw)
                }
                None => SessionDoc::init(chat_id)?,
            }
        };
        // Recover committed outgoing operations even when the snapshot debounce
        // did not run before a crash. Imported updates do not echo as local writes.
        if room_gen >= 2 {
            for (_, bytes) in self.inner.store.pending_chat_updates(chat_id)? {
                doc.doc()
                    .import(&bytes)
                    .map_err(|e| EngineError::Other(e.to_string()))?;
            }
        }
        let doc = Arc::new(doc);
        let persistence = (room_gen >= 2 && !deferred_adoption).then(|| {
            crate::chat_persistence::ChatPersistence::new(
                &doc,
                self.inner.store.clone(),
                chat_id.to_string(),
                chat2_cursor,
            )
        });
        let changed_persistence = persistence.clone();

        let (changed_tx, changed_rx) = watch::channel(0u64);
        let (messages_tx, _) = watch::channel(TranscriptSnapshot::default());
        let transcript_history = Arc::new(Mutex::new(
            crate::transcript_history::TranscriptHistory::default(),
        ));
        let history = transcript_history.clone();
        let watched = messages_tx.clone();
        let weak_doc = Arc::downgrade(&doc);
        let sub = doc.doc().subscribe_root(Arc::new(move |diff| {
            // This callback runs before the change worker can publish. The
            // import origin belongs to the event, so concurrent local commits
            // cannot inherit a remote replay's presentation classification.
            if watched.receiver_count() > 0 {
                if let Some(doc) = weak_doc.upgrade() {
                    lock(&history).observe(doc.doc(), &diff);
                }
            } else {
                *lock(&history) = Default::default();
            }
            if let Some(persistence) = &changed_persistence {
                persistence.dirty(false);
            }
            changed_tx.send_modify(|v| *v = v.wrapping_add(1));
        }));
        // The mirror starts dirty and empty; watch_messages materializes it
        // once on attach instead of maintaining an unwatched transcript.
        let initial_queue = doc.read_queue()?;
        // A queue already present when a handle is materialized came from a
        // persisted snapshot (or a synced checkpoint), not from a prompt the
        // user submitted to this live engine. Keep that recovered work frozen
        // until an explicit prompt / Send now / Steer action thaws it. Rows
        // appended after the handle exists retain the normal automatic drain.
        let recovered_queue_pending = !initial_queue.is_empty();
        let (queue_tx, _) = watch::channel(initial_queue);
        let (rejected_tx, _) = watch::channel(rejected_sends(&doc, now_ms()));

        let handle = Arc::new(ChatDocHandle {
            chat_id: chat_id.to_string(),
            device_id: self.inner.config.device_id.clone(),
            doc: doc.clone(),
            messages_tx,
            transcript_import: Mutex::default(),
            transcript_history,
            queue_tx,
            rejected_tx,
            drain_lock: tokio::sync::Mutex::new(()),
            work_ingress: Mutex::new(()),
            relayed_work: AtomicUsize::new(0),
            absorb_lock: tokio::sync::Mutex::new(()),
            delivery_lock: tokio::sync::Mutex::new(()),
            queue_paused: AtomicBool::new(recovered_queue_pending),
            forward_retry_armed: AtomicBool::new(false),
            forward_failures: AtomicUsize::new(0),
            #[cfg(debug_assertions)]
            paused_drain_tx: watch::channel(0).0,
            mirror_dirty: AtomicBool::new(true),
            last_access: AtomicI64::new(now_ms()),
            snapshot_bytes: AtomicUsize::new(snapshot_len),
            room_gen,
            retired: AtomicBool::new(false),
            checkpointing: Arc::new(AtomicBool::new(false)),
            chat2: Mutex::new(None),
            persistence,
            chat2_pending_local: Mutex::new(Vec::new()),
            publication_failed: AtomicBool::new(false),
            chat2_local_sub: Mutex::new(None),
            _sub: sub,
        });
        // Snapshot recovery may restore several independently edited rows.
        // Each row needs its own checked expiry wake; otherwise a non-head
        // edit could remain displayed as live indefinitely.
        self.arm_existing_queue_edit_expiries(&handle);

        // Edge room join — offline-tolerant AND supervised. `ChatClient` only
        // self-reconnects AFTER a first successful join; a one-shot attempt
        // here (the pre-LRU design) left the doc silently local-only until
        // app restart whenever the dial hit a transient gap — a post-wake
        // network, `Auth::token()` momentarily `None` around a refresh, an
        // edge deploy. The LRU made that dice-roll constant (every reopen),
        // and a watched doc is pinned against eviction, so nothing ever
        // retried: the exact "transcript frozen until restart" report.
        // Retry on the workspace host's capped, jittered backoff; a system
        // wake redials immediately; eviction/purge ends the loop via `weak`.
        if let Some(edge) = &self.inner.config.edge {
            if room_gen >= 2 {
                // Subscription BEFORE the dial (review B3): every local
                // commit lands in the client when connected, else in the
                // pending buffer the join drains — nothing composed during
                // (or before) the dial is lost to the room.
                // A one-time full replay heals history stranded by older clients.
                // Its durable marker is independent of the download cursor.
                if !self.inner.store.chat_outbox_initialized(chat_id)? {
                    let updates = crate::chat2_host::publication_updates(doc.doc())
                        .map_err(EngineError::Other)?;
                    self.inner.store.initialize_chat_outbox(chat_id, &updates)?;
                }
                let weak_push = Arc::downgrade(&handle);
                let publication_store = self.inner.store.clone();
                let publication_chat = chat_id.to_string();
                let sub = doc
                    .doc()
                    .subscribe_local_update(Box::new(move |bytes: &Vec<u8>| {
                        if let Some(handle) = weak_push.upgrade() {
                            // The buffer push happens WHILE HOLDING the client
                            // lock (verify pass: releasing it between the None
                            // check and the push let the join's store+drain
                            // slip between, orphaning the update forever).
                            let batch_id = uuid::Uuid::new_v4().to_string();
                            if let Err(err) = publication_store.enqueue_chat_update(&publication_chat, &batch_id, bytes) {
                                handle.publication_failed.store(true, Ordering::Release);
                                tracing::error!(chat = %publication_chat, %err, "chat2: durable outbox write failed");
                            }
                            let client_guard = lock(&handle.chat2);
                            match &*client_guard {
                                Some(client) => client.enqueue_batch(batch_id, bytes.clone()),
                                None => lock(&handle.chat2_pending_local).push((batch_id, bytes.clone())),
                            }
                        }
                        true
                    }));
                *lock(&handle.chat2_local_sub) = Some(sub);
                // Re-queue survives the adopt: our own pending commands
                // become fresh entries in the new lineage (the
                // processed_commands ledger still guards double execution).
                // Committed AFTER the local-update subscription above — a
                // commit before it never enters the pending buffer or the
                // client, so the requeued command would sit in the local doc
                // and never reach the room (the host would never see it).
                for command in &requeue_commands {
                    let _ = doc.queue_command(command);
                }
                if !self.inner.edge_disconnected.load(Ordering::Acquire) {
                    self.spawn_chat2_join(edge.clone(), &handle, chat2_cursor);
                }
            } else {
                // Straggler gen-1 chat (the s2 client is gone — post-cutover,
                // no device reads or writes an s2 room). The local fat doc
                // serves reads as-is; if we host the chat, seed it onto chat2
                // in the background and the flip converges every device.
                let is_host = chat_row
                    .as_ref()
                    .is_some_and(|c| c.device_id == self.inner.config.device_id);
                if is_host && chat_row.is_some() {
                    // Quiescent-only (review B1): a seed under a live run or
                    // watched transcript would strand everything written
                    // after the rebuild instant in a retired fat lineage.
                    self.spawn_chat2_seed_when_quiet(edge.clone(), chat_id, &handle);
                }
            }
        }
        // Publish only after the durable subscription and bootstrap are installed.
        lock(&self.inner.handles).insert(chat_id.to_string(), handle.clone());
        drop(opening);
        self.spawn_worker(chat_task(self.clone(), Arc::downgrade(&handle), changed_rx));
        self.evict_over_budget();
        Ok(handle)
    }

    /// chat2 relay join (docs/chat2-sync.md C3): deadline on every dial,
    /// capped jittered backoff, wake redial — and the client resolves only
    /// after full catch-up (checkpoint + rows), so "joined" here means
    /// "transcript converged".
    fn spawn_chat2_join(&self, edge: EdgeConfig, handle: &Arc<ChatDocHandle>, cursor: u64) {
        let chat = handle.chat_id.clone();
        let doc = handle.doc.clone();
        let store = self.inner.store.clone();
        let http = self.inner.http.clone();
        let device = self.inner.config.device_id.clone();
        let weak = Arc::downgrade(handle);
        let host = self.clone();
        let mut token_changes = edge.token_changes();
        self.spawn_worker(async move {
            let sink = Arc::new(crate::chat2_host::EngineChatSink::new(&doc, store, chat.clone())
                .with_handle(weak.clone()));
            // The sink holds only a Weak doc ref (a strong one made every
            // chat2 handle read as perma-pinned — LRU eviction dead); this
            // task's own strong ref dies when the join resolves.
            drop(doc);
            let fetcher = Arc::new(crate::chat2_host::EdgeCheckpointFetcher::new(
                http,
                edge.clone(),
                chat.clone(),
            ));
            let url = edge.room_url(format!("/chat2/{chat}/ws"));
            let mut wake = mast_sync::wake::subscribe();
            // Sibling-dial successes end a backoff wait immediately, exactly
            // like the joined clients' own reconnect loops (chat_client.rs).
            // Without this, a NEW chat whose first joins hit a network blip
            // waited out the full accumulated backoff (→30s) while every
            // established room redialed instantly on recovery — fresh sends
            // to new sessions stalled while other chats hummed (2026-08-19
            // user report, reproduced on two networks).
            let mut online = mast_sync::wake::subscribe_online();
            let mut backoff = crate::workspace_host::JOIN_RETRY_BASE;
            loop {
                if weak.upgrade().is_none() {
                    return; // evicted or purged while dialing
                }
                // Dual transport: WS dial + a plain-HTTPS pull/push seam
                // (rows GET / POST on the same bearer auth as the checkpoint
                // fetch) — bootstraps in ~1 RTT and keeps syncing at backoff
                // cadence on networks that never pass the WS upgrade. With
                // the transport, connect resolves immediately (local-first).
                let transport = Arc::new(crate::chat2_host::EdgeChatTransport::new(
                    host.inner.http.clone(),
                    edge.clone(),
                    chat.clone(),
                    device.clone(),
                ));
                let dial = tokio::time::timeout(
                    std::time::Duration::from_secs(60),
                    mast_sync::ChatClient::connect_via_transport(
                        url.clone(),
                        sink.clone(),
                        fetcher.clone(),
                        &device,
                        cursor,
                        transport,
                    ),
                )
                .await;
                match dial {
                    Ok(Ok(client)) => {
                        if matches!(edge.bearer().await, Err(mast_rpc::TokenError::SignedOut)) {
                            return;
                        }
                        let Some(handle) = weak.upgrade() else {
                            return; // evicted mid-dial: drop leaves the room
                        };
                        let mut events = client.events();
                        let mut lifecycle_events = client.events();
                        {
                            // Store + drain under ONE client-lock critical
                            // section: the subscription pushes to the buffer
                            // while holding this same lock, so every commit
                            // is either drained here or enqueued directly
                            // after — never dropped between (verify pass).
                            let mut client_slot = lock(&handle.chat2);
                            if host.inner.edge_disconnected.load(Ordering::Acquire) { return; }
                            let pending: Vec<(String, Vec<u8>)> =
                                std::mem::take(&mut *lock(&handle.chat2_pending_local));
                            for (batch_id, update) in pending {
                                client.enqueue_batch(batch_id, update);
                            }
                            *client_slot = Some(client);
                        }
                        tracing::info!(chat = %chat, "chat2 room joined (converged)");
                        // A missed event, failed POST or actor restart must not
                        // forget rejected operations. Any author can checkpoint
                        // its own durable history, including a non-host desktop.
                        let checkpoint_host = host.clone();
                        let checkpoint_weak = weak.clone();
                        host.spawn_worker(async move {
                            loop {
                                tokio::time::sleep(std::time::Duration::from_secs(10)).await;
                                let Some(handle) = checkpoint_weak.upgrade() else { return };
                                if checkpoint_host.inner.edge_disconnected.load(Ordering::Acquire) { return; }
                                let known = lock(&handle.chat2).as_ref().is_some_and(|c|c.stats().server_known);
                                if known && checkpoint_host.inner.store.rejected_chat_updates(&handle.chat_id).is_ok_and(|v| !v.is_empty()) {
                                    checkpoint_host.spawn_chat2_checkpoint(&handle, "durable-rejection");
                                }
                            }
                        });

                        // Bootstrap heal: a room with NO checkpoint can't
                        // cover its rows' causal deps for cold readers — a
                        // pre-0.1.34 first contact whose init batch never
                        // went up (every reader parks every row on missing
                        // deps, transcript invisible forever), or a host
                        // whose WS pushes strand. The checkpoint is the
                        // universal patch: full doc over plain HTTP. Checked
                        // once, shortly after join (an idle chat never hits
                        // the quiesce tick, so the tick can't be the only
                        // trigger).
                        if host.is_host(&chat) {
                            let host = host.clone();
                            let weak = weak.clone();
                            host.clone().spawn_worker(async move {
                                // With the pull-first transport the client
                                // constructs before any state answer — wait
                                // until the server's view is KNOWN (bounded)
                                // or the all-zero placeholder stats would
                                // misread as "no checkpoint" and upload a
                                // spurious full-doc heal on a thin link.
                                for _ in 0..40u32 {
                                    tokio::time::sleep(std::time::Duration::from_secs(3)).await;
                                    let Some(handle) = weak.upgrade() else { return };
                                    let known = lock(&handle.chat2)
                                        .as_ref()
                                        .is_some_and(|c| c.stats().server_known);
                                    if known {
                                        break;
                                    }
                                }
                                let Some(handle) = weak.upgrade() else { return };
                                let no_checkpoint = lock(&handle.chat2)
                                    .as_ref()
                                    .is_some_and(|c| c.stats().server_known && c.stats().checkpoint_size == 0);
                                let has_content = handle
                                    .doc
                                    .read_entries()
                                    .map(|e| !e.is_empty())
                                    .unwrap_or(false);
                                if no_checkpoint && has_content {
                                    tracing::info!(chat = %handle.chat_id,
                                        "chat2 room has rows but no checkpoint; posting bootstrap checkpoint");
                                    host.spawn_chat2_checkpoint(&handle, "bootstrap");
                                }
                            });
                        }
                        // Host recovery duties (C3): a wiped room needs a
                        // seed checkpoint or fresh readers see only
                        // post-reset rows; rejected pushes reach peers only
                        // through a checkpoint. Watcher dies with the handle.
                        if host.is_host(&chat) {
                            let host = host.clone();
                            let weak = weak.clone();
                            let chat = chat.clone();
                            host.clone().spawn_worker(async move {
                                use mast_sync::chat_client::ChatEvent;
                                loop {
                                    match events.recv().await {
                                        Ok(ChatEvent::ServerReset) => {
                                            let Some(handle) = weak.upgrade() else { return };
                                            tracing::warn!(chat = %chat, "chat2 room reset; posting seed checkpoint");
                                            host.spawn_chat2_checkpoint(&handle, "server-reset");
                                        }
                                        Ok(ChatEvent::PushRejected) => {
                                            let Some(handle) = weak.upgrade() else { return };
                                            tracing::warn!(chat = %chat, "chat2 push rejected; compensating via checkpoint");
                                            host.spawn_chat2_checkpoint(&handle, "push-rejected");
                                        }
                                        Ok(_) => {}
                                        Err(tokio::sync::broadcast::error::RecvError::Lagged(_)) => {}
                                        Err(tokio::sync::broadcast::error::RecvError::Closed) => return,
                                    }
                                }
                            });
                        }
                        drop(handle);
                        if token_changes.is_none() {
                            return;
                        }
                        loop {
                            tokio::select! {
                                event = lifecycle_events.recv() => match event {
                                    Ok(_) | Err(tokio::sync::broadcast::error::RecvError::Lagged(_)) => {}
                                    Err(tokio::sync::broadcast::error::RecvError::Closed) => return,
                                },
                                _ = crate::workspace_host::token_changed(&mut token_changes) => {
                                    if matches!(edge.bearer().await, Err(mast_rpc::TokenError::SignedOut)) {
                                        if let Some(handle) = weak.upgrade() {
                                            lock(&handle.chat2).take();
                                            // Keep journaling local cleanup after credentials disappear.
                                        }
                                        tracing::info!(chat = %chat,
                                            "chat2 credentials removed; leaving room");
                                        return;
                                    }
                                }
                            }
                        }
                    }
                    Ok(Err(err)) => {
                        tracing::warn!(chat = %chat, error = %err,
                            backoff_ms = backoff.as_millis() as u64,
                            "chat2 join failed; retrying");
                    }
                    Err(_) => {
                        tracing::warn!(chat = %chat,
                            backoff_ms = backoff.as_millis() as u64,
                            "chat2 join timed out; retrying");
                    }
                }
                // Drain stale online events first: only successes DURING this
                // wait count, or our own last dial would cut every wait to
                // zero (same discipline as chat_client's wait_backoff).
                while online.try_recv().is_ok() {}
                tokio::select! {
                    _ = tokio::time::sleep(backoff + crate::workspace_host::join_retry_jitter()) => {
                        backoff = (backoff * 2).min(crate::workspace_host::JOIN_RETRY_CAP);
                    }
                    _ = wake.recv() => {
                        backoff = crate::workspace_host::JOIN_RETRY_BASE;
                    }
                    _ = online.recv() => {
                        backoff = crate::workspace_host::JOIN_RETRY_BASE;
                    }
                    _ = crate::workspace_host::token_changed(&mut token_changes) => {
                        backoff = crate::workspace_host::JOIN_RETRY_BASE;
                    }
                }
            }
        });
    }

    /// Host-side chat2 seed (docs/chat2-sync.md M1/M2): rebuild thin, POST
    /// the seed checkpoint, persist the thin lineage locally, THEN flip the
    /// registry — each step idempotent, a crash before the flip leaves the
    /// chat on s2 and the next open retries (M5).
    /// Defer a chat2 seed until the chat is verifiably quiet: the s2 room has
    /// joined (the rebuild must include every row the room holds — seeding
    /// from the pre-backfill local doc forked other devices' rows into the
    /// retired lineage) and the doc frontier has stopped moving (a
    /// nudge-burst in flight — an incoming queued command — must land and
    /// execute first). Holds only a weak handle: eviction ends the wait.
    fn spawn_chat2_seed_when_quiet(
        &self,
        edge: EdgeConfig,
        chat_id: &str,
        handle: &Arc<ChatDocHandle>,
    ) {
        const TICK: std::time::Duration = std::time::Duration::from_millis(500);
        const QUIET_TICKS: u32 = 4; // 2s of frontier silence
        if !lock(&self.inner.seed_waiting).insert(chat_id.to_string()) {
            return; // a quiet-waiter is already armed for this chat
        }
        let host = self.clone();
        let chat = chat_id.to_string();
        let weak = Arc::downgrade(handle);
        self.spawn_worker(async move {
            async {
                // The old join-wait gate (seed only after the s2 room had
                // backfilled) is gone with the s2 client: no device writes
                // an s2 room anymore, so the host's local doc IS the
                // authority for a straggler gen-1 chat. Only the quiet gate
                // remains (no seed under a moving frontier).
                let mut quiet = 0u32;
                let mut last_vv: Option<Vec<u8>> = None;
                loop {
                    tokio::time::sleep(TICK).await;
                    let Some(handle) = weak.upgrade() else { return };
                    if handle.retired.load(Ordering::Relaxed) {
                        return;
                    }
                    let vv = handle.doc.doc().oplog_vv().encode();
                    if last_vv.as_ref() == Some(&vv) {
                        quiet += 1;
                        if quiet >= QUIET_TICKS {
                            let doc = handle.doc.clone();
                            drop(handle);
                            host.spawn_chat2_seed(edge, &chat, doc);
                            return;
                        }
                    } else {
                        quiet = 0;
                        last_vv = Some(vv);
                    }
                }
            }
            .await;
            // Cleared on EVERY exit path so an aborted wait (evicted handle,
            // room never joined, seed handed off) can re-arm later.
            lock(&host.inner.seed_waiting).remove(&chat);
        });
    }

    fn spawn_chat2_seed(&self, edge: EdgeConfig, chat_id: &str, doc: Arc<SessionDoc>) {
        {
            let mut seeding = lock(&self.inner.seeding);
            if !seeding.insert(chat_id.to_string()) {
                return; // seed already in flight
            }
        }
        let host = self.clone();
        let chat = chat_id.to_string();
        self.spawn_worker(async move {
            let outcome = host.seed_chat2(&edge, &chat, doc).await;
            lock(&host.inner.seeding).remove(&chat);
            match outcome {
                Ok(()) => {
                    tracing::info!(chat = %chat, "chat2 seeded; registry flipped to roomGen 2");
                }
                Err(err) => {
                    tracing::warn!(chat = %chat, error = %err,
                        "chat2 seed failed; chat stays on s2 (retries next open)");
                }
            }
        });
    }

    async fn seed_chat2(
        &self,
        edge: &EdgeConfig,
        chat_id: &str,
        doc: Arc<SessionDoc>,
    ) -> Result<(), String> {
        use base64::Engine as _;
        let vv_at_rebuild = doc.doc().oplog_vv().encode();
        let rebuilt = mast_doc::rebuild::rebuild_thin_doc(&doc).map_err(|e| e.to_string())?;
        // The seed's own doc ref must be gone before the pinned re-check
        // below: `pinned` reads `Arc::strong_count(&handle.doc) > 1`, and
        // holding this clone made that true unconditionally — every seed
        // aborted "became active mid-seed" and the cutover never flipped a
        // single chat (v0.1.32 DOA).
        drop(doc);
        if !rebuilt.sidecar.is_empty() {
            // Sidecar PARKED (docs/chat2-sync.md A2): full outputs are not
            // uploaded; they survive in the rollback snapshot + run journal.
            tracing::info!(chat = %chat_id, payloads = rebuilt.sidecar.len(),
                "chat2 seed: sidecar parked; outputs stay local");
        }
        let snapshot = rebuilt.doc.export_snapshot().map_err(|e| e.to_string())?;
        let frontier = rebuilt.doc.doc().oplog_vv().encode();
        let bearer = edge.bearer().await.map_err(|e| e.to_string())?;
        let url = format!(
            "{}/chat2/{}/checkpoint?seqCovered=0",
            edge.url.trim_end_matches('/'),
            chat_id
        );
        let res = self
            .inner
            .http
            .post(&url)
            .bearer_auth(&bearer)
            .header(
                "x-chat2-frontier",
                base64::engine::general_purpose::STANDARD.encode(&frontier),
            )
            .body(snapshot.clone())
            .send()
            .await
            .map_err(|e| format!("seed checkpoint POST: {}", describe_http_error(e)))?;
        if !res.status().is_success() {
            return Err(format!("seed checkpoint HTTP {}", res.status()));
        }
        // PINNED RE-CHECK before anything irreversible (review B1): if a
        // run/watcher attached during the rebuild+POST, abort — everything
        // they write would fork away from the thin lineage. The orphan
        // checkpoint in the chat2 room is harmless (wholly replaced by the
        // next seed's seqCovered=0 POST); the chat stays on s2 and the next
        // quiet open retries.
        {
            let handles = lock(&self.inner.handles);
            if let Some(handle) = handles.get(chat_id) {
                if self.seed_blocked(handle) {
                    return Err("chat became active mid-seed; aborted before flip".into());
                }
                // Frontier seal (review B1's TOCTOU): ANY doc movement since
                // the rebuild — a synced remote row, a local write that has
                // already released its doc ref — means the thin lineage is
                // missing it. Borrowed read (no Arc clone: that would trip
                // the pinned check we just passed).
                if handle.doc.doc().oplog_vv().encode() != vv_at_rebuild {
                    return Err("doc advanced mid-seed; aborted before flip".into());
                }
            }
        }
        // Rollback copy of the fat lineage BEFORE the thin one replaces it —
        // never overwriting an existing copy (review B5).
        let rollback_id = format!("{chat_id}.pre-chat2");
        if matches!(self.inner.store.load_snapshot(&rollback_id), Ok(None))
            && let Ok(Some(old)) = self.inner.store.load_snapshot(chat_id)
        {
            let _ = self.inner.store.save_snapshot(&rollback_id, &old);
        }
        self.inner
            .store
            .save_snapshot_with_cursor(chat_id, &snapshot, 0, crate::chat2_host::CHAT2_DOC_EPOCH)
            .map_err(|e| e.to_string())?;
        // Registry flip LAST — the cutover signal every device dials by.
        let flipped = self
            .workspace()
            .ok_or("no workspace host")?
            .set_chat_room_gen(chat_id, 2)
            .map_err(|e| e.to_string())?;
        if !flipped {
            return Err("chat row vanished during seed".into());
        }
        // The live handle still holds the FAT doc on the s2 room. Retire it:
        // it must never persist again (it would clobber the thin lineage);
        // drop it entirely when unpinned so the next open converges onto
        // chat2. A pinned (watched/running) handle keeps working against s2
        // until it closes — the flip is registry-side, readers already moved.
        let dropped = {
            let mut handles = lock(&self.inner.handles);
            if let Some(handle) = handles.get(chat_id) {
                handle.retired.store(true, Ordering::Relaxed);
                // Drop unless a live WRITER holds the doc. Watchers do not
                // keep the fat handle alive: their streams end with it and
                // they resubscribe onto the chat2 adopt path (the same
                // contract the cutover watcher enforces for remote flips).
                if Arc::strong_count(&handle.doc) == 1 {
                    handles.remove(chat_id);
                    true
                } else {
                    false
                }
            } else {
                false
            }
        };
        tracing::info!(chat = %chat_id, handle_dropped = dropped, "chat2 seed complete");
        Ok(())
    }

    /// Boot-time transcript salvage (born-gen2 aftermath, 2026-08-11): a chat
    /// we host whose chat2 doc has NO message entries while its run journal
    /// has events lost its transcript to a stuck s2 handle (the retired flag
    /// suppressed every snapshot save; the post-restart reopen born a blank
    /// lineage). The full fat doc still exists in the legacy s2 room — the
    /// stuck engine pushed every op into it until it died — and sometimes in
    /// a `.pre-chat2` rollback on disk. Re-append its entries (thinned) into
    /// the LIVE chat2 lineage as ordinary incremental updates: no lineage
    /// replacement, no checkpoint surgery, every device converges through
    /// the normal room flow. Idempotent: a doc with any message entry is
    /// never touched, and the salvage only runs on the hosting device.
    pub fn spawn_transcript_salvage(&self, journals_dir: std::path::PathBuf) {
        let host = self.clone();
        self.spawn_worker(async move {
            // Let boot settle (registry load, room joins) before sweeping.
            tokio::time::sleep(std::time::Duration::from_secs(5)).await;
            let Some(ws) = host.workspace() else { return };
            let chats: Vec<mast_proto::Chat> = ws.watch_chats().borrow().clone();
            for chat in chats {
                if chat.device_id != host.inner.config.device_id {
                    continue; // only the host owns its chats' history
                }
                if chat.room_gen.unwrap_or(1) < 2 {
                    continue; // still s2-mode: transcript lives in its room
                }
                let journal = journals_dir.join(format!("{}.jsonl", chat.id));
                let journaled = std::fs::metadata(&journal)
                    .map(|m| m.len() > 0)
                    .unwrap_or(false);
                if !journaled {
                    continue; // never ran here — an empty doc is just new
                }
                if let Err(err) = host.salvage_chat_transcript(&chat.id).await {
                    tracing::warn!(chat = %chat.id, error = %err, "transcript salvage failed");
                }
            }
        });
    }

    async fn salvage_chat_transcript(&self, chat_id: &str) -> Result<(), String> {
        let handle = self.open(chat_id).map_err(|e| e.to_string())?;
        if !handle
            .doc()
            .read_entries()
            .map_err(|e| e.to_string())?
            .is_empty()
        {
            return Ok(()); // transcript present — nothing lost
        }
        // Fat source: the M3 adopt's rollback copy on disk. (The other
        // source — the legacy s2 room — went away with the s2 client; any
        // transcript that existed only there was salvaged by earlier
        // releases or is reachable in the room's storage server-side.)
        let rollback_id = format!("{chat_id}.pre-chat2");
        let fat_bytes = self.inner.store.load_snapshot(&rollback_id).ok().flatten();
        let Some(bytes) = fat_bytes else {
            return Ok(()); // no fat lineage anywhere — genuinely empty chat
        };
        let raw = loro::LoroDoc::new();
        raw.import(&bytes).map_err(|e| e.to_string())?;
        let fat = SessionDoc::from_doc(raw);
        // Thin before appending (docs/chat2-sync.md A2): full outputs are
        // parked, exactly like a seed — they survive in the rollback copy
        // saved below and the run journal.
        let rebuilt = mast_doc::rebuild::rebuild_thin_doc(&fat).map_err(|e| e.to_string())?;
        let entries = rebuilt.doc.read_entries().map_err(|e| e.to_string())?;
        if entries.is_empty() {
            return Ok(());
        }
        if matches!(self.inner.store.load_snapshot(&rollback_id), Ok(None)) {
            let _ = self.inner.store.save_snapshot(&rollback_id, &bytes);
        }
        // Re-check emptiness at the last instant: a run that started during
        // the room fetch must not get history interleaved under it.
        if !handle
            .doc()
            .read_entries()
            .map_err(|e| e.to_string())?
            .is_empty()
        {
            return Err("doc gained entries mid-salvage; aborted".into());
        }
        for entry in &entries {
            handle
                .doc()
                .push_message(entry)
                .map_err(|e| e.to_string())?;
        }
        tracing::info!(chat = %chat_id, entries = entries.len(),
            "transcript salvaged into chat2 lineage");
        Ok(())
    }

    /// chat2 host duties on the doc-quiesce tick (docs/chat2-sync.md C3):
    /// - threshold checkpoint: when the room's row log passes 512KB or 200
    ///   rows, post a full checkpoint so cold readers load one compact blob
    ///   instead of replaying the log (the alert-shaped growth bound);
    /// - tail sidecar: publish the last-64 transcript JSON for thin/instant
    ///   readers (the iOS fallback path).
    async fn chat2_maintenance(&self, handle: &Arc<ChatDocHandle>) {
        if handle.retired.load(Ordering::Relaxed) {
            return;
        }
        let stats = match &*lock(&handle.chat2) {
            Some(client) => client.stats(),
            None => return,
        };
        let Some(edge) = self.inner.config.edge.clone() else {
            return;
        };
        let chat_id = handle.chat_id.clone();
        // A whale's last 64 joined messages can still contain its entire
        // history. Materialization/encoding must not occupy a network worker.
        let doc = handle.doc.clone();
        let body = tokio::task::spawn_blocking(move || {
            let tail =
                mast_doc::materialize_tail(&doc, now_ms(), mast_doc::TAIL_MESSAGE_COUNT).ok()?;
            serde_json::to_vec(&tail).ok()
        })
        .await
        .ok()
        .flatten();
        if let Some(body) = body {
            let http = self.inner.http.clone();
            let edge_tail = edge.clone();
            let chat = chat_id.clone();
            self.spawn_worker(async move {
                let Ok(bearer) = edge_tail.bearer().await else {
                    return;
                };
                let url = format!(
                    "{}/chat2/{}/tail",
                    edge_tail.url.trim_end_matches('/'),
                    chat
                );
                let _ = http
                    .put(&url)
                    .bearer_auth(&bearer)
                    .header("content-type", "application/json")
                    .body(body)
                    .send()
                    .await;
            });
        }
        // Threshold checkpoint (rowBytes > 512KB || rows > 200), one in
        // flight at a time (review H1).
        if stats.row_bytes <= 512 * 1024 && stats.row_count <= 200 {
            return;
        }
        self.spawn_chat2_checkpoint(handle, "threshold");
    }

    /// POST a full checkpoint for a chat2 room (one in flight per handle).
    /// Callers: the quiesce-tick threshold above, and the client recovery
    /// events (`ServerReset` — a wiped room needs a seed checkpoint or every
    /// fresh reader sees only post-reset rows; `PushRejected` — the rejected
    /// ops reach peers only through a checkpoint).
    fn spawn_chat2_checkpoint(&self, handle: &Arc<ChatDocHandle>, reason: &'static str) {
        if self.inner.edge_disconnected.load(Ordering::Acquire) {
            return;
        }
        use base64::Engine as _;
        let Some(edge) = self.inner.config.edge.clone() else {
            return;
        };
        let stats = match &*lock(&handle.chat2) {
            Some(client) => client.stats(),
            None => return,
        };
        let chat_id = handle.chat_id.clone();
        if handle
            .checkpointing
            .compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
            .is_err()
        {
            return;
        }
        let in_flight = handle.checkpointing.clone();
        let publication_store = self.inner.store.clone();
        let snapshot_doc = handle.doc.clone();
        let seq_covered = stats.cursor;
        let http = self.inner.http.clone();
        let weak_note = Arc::downgrade(handle);
        self.spawn_worker(async move {
            let store = publication_store.clone();
            let chat = chat_id.clone();
            let prepared = tokio::task::spawn_blocking(move || {
                let rejected = store.rejected_chat_updates(&chat).unwrap_or_default();
                let snapshot = snapshot_doc.export_snapshot().ok()?;
                let frontier = loro::LoroDoc::decode_import_blob_meta(&snapshot, true).ok()?.partial_end_vv.encode();
                let vv = loro::VersionVector::decode(&frontier).ok()?;
                let covered_rejections: Vec<String> = rejected.into_iter().filter_map(|(id, bytes)| {
                    loro::LoroDoc::decode_import_blob_meta(&bytes, true).ok()
                        .filter(|m| vv.includes_vv(&m.partial_end_vv)).map(|_| id)
                }).collect();
                Some((snapshot, frontier, covered_rejections))
            }).await;
            let Ok(Some((snapshot, frontier, covered_rejections))) = prepared else {
                in_flight.store(false, Ordering::Release);
                return;
            };

            let Ok(bearer) = edge.bearer().await else {
                in_flight.store(false, Ordering::Release);
                return;
            };
            let url = format!(
                "{}/chat2/{}/checkpoint?seqCovered={}",
                edge.url.trim_end_matches('/'),
                chat_id,
                seq_covered
            );
            let size = snapshot.len() as u64;
            match http
                .post(&url)
                .timeout(std::time::Duration::from_secs(300))
                .bearer_auth(&bearer)
                .header(
                    "x-chat2-frontier",
                    base64::engine::general_purpose::STANDARD.encode(&frontier),
                )
                .body(snapshot)
                .send()
                .await
            {
                Ok(res) if res.status().is_success() => {
                    tracing::info!(chat = %chat_id, seq_covered, reason, "chat2 checkpoint posted");
                    for batch_id in &covered_rejections {
                        if let Err(err) = publication_store.acknowledge_chat_update(&chat_id,batch_id) {
                            tracing::warn!(%err, "chat2: checkpoint obligation retirement failed; will retry");
                        }
                    }

                    if let Some(handle) = weak_note.upgrade()
                        && let Some(client) = &*lock(&handle.chat2)
                    {
                        client.note_checkpoint(seq_covered, size);
                    }
                }
                Ok(res) => {
                    tracing::warn!(chat = %chat_id, status = res.status().as_u16(),
                        "chat2 checkpoint rejected");
                }
                Err(err) => {
                    let err = describe_http_error(err);
                    tracing::warn!(chat = %chat_id, error = %err, "chat2 checkpoint POST failed");
                }
            }
            in_flight.store(false, Ordering::Release);
        });
    }

    /// LRU eviction: while the warm set exceeds [`WARM_DOC_CAP`] or the
    /// resident estimate exceeds `DOC_LRU_BYTE_BUDGET`, close the
    /// least-recently-touched unpinned docs. Pinned (never evicted):
    /// - watched docs (`messages_tx` has receivers — a UI transcript);
    /// - docs with a live writer (`Arc<SessionDoc>` held outside the handle —
    ///   a run streaming into it);
    /// - host-side docs with pending commands (the executor owes them work).
    ///
    /// Eviction flushes a final snapshot, so reopen loses nothing; missed
    /// remote updates re-arrive through the room join's VV backfill.
    fn evict_over_budget(&self) {
        let mut by_age: Vec<(i64, String)> = {
            let handles = lock(&self.inner.handles);
            handles
                .values()
                .map(|h| (h.last_access.load(Ordering::Relaxed), h.chat_id.clone()))
                .collect()
        };
        by_age.sort_unstable();
        for (last_access, chat_id) in by_age {
            if now_ms() - last_access < EVICT_MIN_IDLE_MS {
                // Sorted oldest-first: everything after this is younger.
                return;
            }
            let (count, estimate) = {
                let handles = lock(&self.inner.handles);
                (
                    handles.len(),
                    handles
                        .values()
                        .map(|h| h.resident_estimate())
                        .sum::<usize>(),
                )
            };
            if count <= WARM_DOC_CAP && estimate <= mast_doc::DOC_LRU_BYTE_BUDGET {
                return;
            }
            let evicted = {
                let mut handles = lock(&self.inner.handles);
                match handles.get(&chat_id) {
                    Some(handle) if !self.pinned(handle) => {
                        let handle = handles.remove(&chat_id);
                        // Until the final save lands, queue peeks read this
                        // handle rather than the older snapshot on disk.
                        if let Some(handle) = &handle {
                            lock(&self.inner.evicting).insert(chat_id.clone(), handle.clone());
                        }
                        handle
                    }
                    _ => None,
                }
            };
            if let Some(handle) = evicted {
                // Final flush outside the map lock; ≤1s of changes could be
                // pending in the snapshot debounce.
                self.save_snapshot(&handle);
                self.remember_queue_hint(&handle);
                let mut evicting = lock(&self.inner.evicting);
                if evicting.get(&chat_id).is_some_and(|held| Arc::ptr_eq(held, &handle)) {
                    evicting.remove(&chat_id);
                }
                drop(evicting);
                tracing::debug!(chat = %handle.chat_id, "doc evicted (LRU)");
            }
        }
    }

    /// Seed-specific activity gate: a live WRITER (a run's doc ref) or
    /// pending host commands block a seed — watchers do NOT. Pure readers
    /// cannot lose writes, and the flip drops the handle so their streams
    /// end and resubscribe onto the chat2 adopt path. `pinned()` below keeps
    /// counting watchers for EVICTION, where a watched doc must stay
    /// resident. (Watcher-pinned seeds made "open a chat to look at it"
    /// self-defeating: the act of viewing blocked its own migration.)
    fn seed_blocked(&self, handle: &Arc<ChatDocHandle>) -> bool {
        if Arc::strong_count(&handle.doc) > 1 {
            return true;
        }
        if self.is_host(&handle.chat_id) {
            let is_processed = |id: &str| self.inner.store.is_processed(id).unwrap_or(false);
            match handle.doc.read_commands() {
                Ok(commands) => commands
                    .iter()
                    .any(|c| c.status == SessionCommandStatus::Pending && !is_processed(&c.id)),
                // Unreadable ledger: never flip blind.
                Err(_) => true,
            }
        } else {
            false
        }
    }

    fn pinned(&self, handle: &Arc<ChatDocHandle>) -> bool {
        // Durable batches may outlive this handle. Only failed disk writes
        // require retaining the in-memory copy until persistence recovers.
        if handle.publication_failed.load(Ordering::Acquire) {
            return true;
        }
        if handle.messages_tx.receiver_count() > 0 {
            return true;
        }
        // The handle itself holds one doc ref; more means a live writer.
        if Arc::strong_count(&handle.doc) > 1 {
            return true;
        }
        if self.is_host(&handle.chat_id) {
            let is_processed = |id: &str| self.inner.store.is_processed(id).unwrap_or(false);
            match handle.doc.read_commands() {
                Ok(commands) => commands
                    .iter()
                    .any(|c| c.status == SessionCommandStatus::Pending && !is_processed(&c.id)),
                // Unreadable ledger: keep the doc, never evict blind.
                Err(_) => true,
            }
        } else {
            false
        }
    }

    /// Probe every open chat's room (window-focus liveness sweep). Each
    /// room ignores the hint unless it has been broadcast-quiet ≥30s.
    pub fn probe_open_chats(&self) {
        let handles: Vec<Arc<ChatDocHandle>> =
            lock(&self.inner.handles).values().cloned().collect();
        for handle in handles {
            // chat2 rooms verify liveness on user signals — a
            // deaf-but-ponging DO otherwise freezes a watched transcript
            // for the whole background probe quiet window.
            if let Some(chat2) = lock(&handle.chat2).as_ref() {
                chat2.probe();
            }
        }
    }

    /// Window-focus fast path: one cheap HTTP probe of the edge decides
    /// whether to un-park every reconnect backoff NOW (success → online
    /// event → immediate redials with fresh backoff) or to leave them
    /// backing off (failure — a dial can't succeed either, so don't burn
    /// the attempt). Recovery rides the "user looked at the app" event
    /// instead of timer luck.
    pub fn probe_edge_reachability(&self) {
        let Some(edge) = self.inner.config.edge.clone() else {
            return;
        };
        let Ok(runtime) = tokio::runtime::Handle::try_current() else {
            return;
        };
        let url = format!("{}/health", edge.url.trim_end_matches('/'));
        let http = self.inner.http.clone();
        self.spawn_worker_on(&runtime, async move {
            let res = http
                .get(&url)
                .timeout(std::time::Duration::from_secs(3))
                .send()
                .await;
            if let Ok(res) = res
                && res.status().is_success()
            {
                mast_sync::wake::notify_online();
            }
        });
    }

    /// The in-flight queued-attachment transfer set: current entries first,
    /// then a fresh snapshot per landed chunk (see `push_attachments`).
    pub fn watch_transfers(&self) -> watch::Receiver<Vec<mast_proto::TransferProgress>> {
        self.inner.transfers.subscribe()
    }

    /// Publish one transfer's progress (upserted by uploadId).
    fn transfer_progress_set(&self, upload_id: &str, file_name: &str, done: u64, total: u64) {
        self.inner.transfers.send_modify(|list| {
            match list.iter_mut().find(|t| t.upload_id == upload_id) {
                Some(t) => {
                    t.done = done;
                    t.total = total;
                }
                None => list.push(mast_proto::TransferProgress {
                    upload_id: upload_id.to_string(),
                    file_name: file_name.to_string(),
                    done,
                    total,
                }),
            }
        });
    }

    /// Retire a transfer's progress entry (commit landed, or the attempt
    /// failed and the retry will re-publish).
    fn transfer_progress_clear(&self, upload_id: &str) {
        self.inner.transfers.send_modify(|list| {
            list.retain(|t| t.upload_id != upload_id);
        });
    }

    /// The connectivity stream: current posture first, then every change.
    /// Lazily starts a monitor — a 1s recompute over in-memory stats
    /// (atomics + small locks), published only when the value changes. The
    /// retry countdown renders client-side from `retry_at_ms`, so quiet
    /// periods emit nothing at all.
    pub fn watch_connectivity(&self) -> watch::Receiver<mast_proto::Connectivity> {
        let tx = self
            .inner
            .connectivity
            .get_or_init(|| watch::channel(self.compute_connectivity()).0);
        let rx = tx.subscribe();
        if !self.inner.connectivity_started.swap(true, Ordering::SeqCst)
            && tokio::runtime::Handle::try_current().is_ok()
        {
            let host = self.clone();
            self.spawn_worker(async move {
                let mut tick = tokio::time::interval(std::time::Duration::from_secs(1));
                tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
                loop {
                    tick.tick().await;
                    let next = host.compute_connectivity();
                    if let Some(tx) = host.inner.connectivity.get() {
                        tx.send_if_modified(|cur| {
                            if *cur == next {
                                false
                            } else {
                                *cur = next;
                                true
                            }
                        });
                    }
                }
            });
        }
        rx
    }

    /// One snapshot of the edge posture: OS path status beats registry-room
    /// state beats per-chat rooms. `Disabled` (the default) = local profile.
    ///
    /// Degradation is HYSTERETIC (v0.2.12 feedback): a room mid-join, an
    /// idle link waking for a send, or a navigation-triggered dial all read
    /// "disconnected" for a few hundred ms on a healthy network — surfacing
    /// those flashed amber warnings and "Queued" badges at every chat
    /// switch. Raw degradation must persist [`DEGRADE_GRACE`] before it is
    /// reported; recovery reports instantly.
    fn compute_connectivity(&self) -> mast_proto::Connectivity {
        use mast_proto::{ChatConnectivity, Connectivity, ConnectivityState};
        let workspace = self.workspace();
        let edge_expected = self.inner.config.edge.is_some()
            || workspace.as_ref().is_some_and(|w| w.edge_expected());
        if !edge_expected {
            return Connectivity::default();
        }
        let now = std::time::Instant::now();
        let mut grace = lock(&self.inner.connectivity_grace);
        let statuses = self.sync_statuses();
        grace.retain_chats(|id| statuses.iter().any(|(chat_id, _)| chat_id == id));
        let chats = statuses
            .into_iter()
            .map(|(chat_id, stats)| {
                let stats = stats.unwrap_or_default();
                let connected = !grace.degraded(GraceKey::Chat(&chat_id), !stats.connected, now);
                ChatConnectivity {
                    chat_id,
                    connected,
                    pending_pushes: stats.pending_pushes,
                }
            })
            .collect();
        let reconnect = workspace.as_ref().and_then(|w| w.reconnect_state());
        let registry_connected = workspace
            .as_ref()
            .and_then(|w| w.sync_status())
            .is_some_and(|s| s.connected);
        let path_offline =
            grace.degraded(GraceKey::OsPath, mast_sync::wake::path_is_offline(), now);
        let registry_down = grace.degraded(GraceKey::Registry, !registry_connected, now);
        let (state, retry_at_ms, last_failure) = if path_offline {
            (
                ConnectivityState::Offline,
                0,
                reconnect.and_then(|r| r.last_failure),
            )
        } else if !registry_down {
            (ConnectivityState::Connected, 0, None)
        } else {
            let reconnect = reconnect.unwrap_or_default();
            (
                ConnectivityState::Reconnecting,
                reconnect.retry_at_ms,
                reconnect.last_failure,
            )
        };
        Connectivity {
            state,
            retry_at_ms,
            last_failure,
            chats,
        }
    }

    /// Per-open-chat room introspection for SyncStatus / `zeron sync`.
    /// `None` room = still dialing (join retry loop) or edge-less.
    pub fn sync_statuses(&self) -> Vec<(String, Option<mast_sync::ChatStatsSnapshot>)> {
        let handles: Vec<Arc<ChatDocHandle>> =
            lock(&self.inner.handles).values().cloned().collect();
        let mut rows: Vec<(String, Option<mast_sync::ChatStatsSnapshot>)> = handles
            .iter()
            .map(|h| {
                (
                    h.chat_id.clone(),
                    lock(&h.chat2).as_ref().map(|client| client.stats()),
                )
            })
            .collect();
        rows.sort_by(|a, b| a.0.cmp(&b.0));
        rows
    }

    /// Drop a chat's doc unconditionally and delete its local snapshot — the
    /// chat is gone (DeleteChat / DeleteSpace cascade). Watchers see the
    /// stream end; a racing writer keeps its orphaned doc until the run ends.
    pub fn purge_chat(&self, chat_id: &str) {
        let removed = lock(&self.inner.handles).remove(chat_id);
        drop(removed);
        if let Err(err) = self.inner.store.delete_snapshot(chat_id) {
            tracing::warn!(chat = %chat_id, error = %err, "snapshot delete failed");
        }
    }

    /// Erase this device's copy of a permanently purged chat's session
    /// document: the cached handle, the snapshot with its cursor, epoch and
    /// publication outbox, and the `.pre-chat2` rollback snapshot. Unlike
    /// [`Self::purge_chat`], which Delete Chat uses and which logs a failed
    /// delete, this returns it so the caller retries. Idempotent. Never
    /// touches the synced document on the server or other devices' copies.
    pub fn purge_chat_data(&self, chat_id: &str) -> Result<(), EngineError> {
        drop(lock(&self.inner.handles).remove(chat_id));
        let rollback = self.inner.store.delete_snapshot(&format!("{chat_id}.pre-chat2"));
        self.inner.store.delete_snapshot(chat_id)?;
        rollback?;
        Ok(())
    }

    /// Whether a snapshot of `chat_id` is stored on this device. Tests and diagnostics.
    #[doc(hidden)]
    pub fn has_local_snapshot(&self, chat_id: &str) -> bool {
        self.inner.store.has_snapshot(chat_id).unwrap_or(false)
    }

    /// Composer path: append an immutable pending command entry (rule 1). Durable by
    /// construction — the change subscription kicks the drain, so a local host executes
    /// immediately and an offline doc simply holds the entry until it syncs.
    pub fn queue_command(
        &self,
        chat_id: &str,
        payload: SessionCommandPayload,
    ) -> Result<String, EngineError> {
        self.queue_command_with_transfers(chat_id, payload, Vec::new())
    }

    /// [`Self::queue_command`] plus queued-attachment transfers: the command's
    /// `pending://` refs name bytes already committed to THIS device's uploads
    /// dir; when another device hosts the chat, a background task pushes them
    /// over the peer link (retry until they land) while the command is
    /// already durably queued. The send is a local write — attachment bytes
    /// chase it, never gate it (2026-08-19 incident).
    pub fn queue_command_with_transfers(
        &self,
        chat_id: &str,
        payload: SessionCommandPayload,
        transfers: Vec<crate::uploads::AttachmentTransfer>,
    ) -> Result<String, EngineError> {
        self.refuse_unstarted_role_chat(chat_id)?;
        self.queue_command_inner(chat_id, new_id(), payload, transfers, None)
            .map(|(id, _)| id)
    }

    /// A standing role's first-start chat takes no message but its own launch's
    /// (which queues through `queue_command_with_id`): until the role adopts it
    /// the chat is hidden, and a message sent to it would run where no one can
    /// see the answer.
    /// The resolution of a message refused on a provisional Manager chat. It is
    /// final: a user's Retry Delivery never re-issues it, so a message that was
    /// not authorized cannot reach the chat after the role adopts it.
    const UNAUTHORIZED_FIRST_MESSAGE: &str = "this Manager has not started yet";

    /// For a provisional first-start chat, the command id and the user message
    /// id of its own launch (empty when the marker names no operation); `None`
    /// for any other chat. A retry of a rejected or expired launch re-issues
    /// the same message under a new command id, so the message id is what
    /// identifies it.
    fn provisional_launch_ids(&self, chat_id: &str) -> Option<(String, String)> {
        let chat = self.workspace()?.chat(chat_id).ok().flatten()?;
        chat.standing_role_provisional()?;
        Some(
            chat.standing_role_provisional_operation()
                .map(|operation| {
                    (
                        mast_proto::derive_id(operation, mast_proto::roles::COMMAND),
                        mast_proto::derive_id(operation, mast_proto::roles::MESSAGE),
                    )
                })
                .unwrap_or_default(),
        )
    }

    fn refuse_unstarted_role_chat(&self, chat_id: &str) -> Result<(), EngineError> {
        let provisional = self
            .workspace()
            .and_then(|workspace| workspace.chat(chat_id).ok().flatten())
            .is_some_and(|chat| chat.standing_role_provisional().is_some());
        if provisional {
            return Err(EngineError::Other(
                "this Manager has not started yet; start it from the project's Manager row".into(),
            ));
        }
        Ok(())
    }

    /// Queue a command with a stable client-supplied identity, so a lost
    /// acknowledgement can be retried without dispatching the command twice.
    pub fn queue_command_with_transfers_and_id(
        &self, chat_id: &str, command_id: &str, payload: SessionCommandPayload,
        transfers: Vec<crate::uploads::AttachmentTransfer>,
    ) -> Result<String, EngineError> {
        self.queue_command_from_sender(chat_id, command_id, payload, transfers, None)
    }

    /// [`Self::queue_command_with_transfers_and_id`] for a message an agent
    /// chat sent: `source_chat_id` rides on the entry so the host can deliver
    /// that sender's earlier queued notes ahead of it.
    pub fn queue_command_from_sender(
        &self, chat_id: &str, command_id: &str, payload: SessionCommandPayload,
        transfers: Vec<crate::uploads::AttachmentTransfer>, source_chat_id: Option<String>,
    ) -> Result<String, EngineError> {
        if command_id.is_empty() || command_id.len() > 64 {
            return Err(EngineError::Other("invalid command id".into()));
        }
        self.refuse_unstarted_role_chat(chat_id)?;
        self.queue_command_inner(chat_id, command_id.to_owned(), payload, transfers, source_chat_id)
            .map(|(id, _)| id)
    }

    /// Serialize composer Run/Steer commands with a Manager role rotation.
    pub async fn queue_user_command(
        &self, chat_id: &str, command_id: Option<&str>, payload: SessionCommandPayload,
        transfers: Vec<crate::uploads::AttachmentTransfer>, source_chat_id: Option<String>,
    ) -> Result<String, EngineError> {
        let handle = self.open(chat_id)?;
        let _drain = handle.drain_lock.lock().await;
        let chain = self.committed_handoff_chain(chat_id)?;
        let target = chain.last().expect("chain has source");
        let target_handle = self.open(target)?;
        let _target = if target != chat_id { Some(target_handle.drain_lock.lock().await) } else { None };
        if self.committed_handoff_chain(chat_id)? != chain { return Err(EngineError::Other("Manager handoff changed during send; retry".into())); }
        if target != chat_id && matches!(&payload, SessionCommandPayload::Steer { .. }) {
            if self.workspace().and_then(|workspace| crate::credit_fallback::worker_swap_completed_to(workspace, chat_id)).is_some() {
                return Err(EngineError::Other(format!("This worker was replaced by chat {target}; send the message to it instead")));
            }
            return Err(EngineError::Other("The Manager changed during steering; send the message to the successor instead".into()));
        }
        if let Some(id) = command_id {
            for previous in chain.iter().take(chain.len().saturating_sub(1)) {
                if self.open(previous)?.doc.read_commands()?.iter().any(|command| command.id == id) { return Ok(id.into()); }
            }
        }
        let message_id = match &payload {
            SessionCommandPayload::Run { message_id, .. } | SessionCommandPayload::RunWithInstructions { message_id, .. } => Some(message_id.as_str()),
            SessionCommandPayload::Steer { message_id, .. } => message_id.as_deref(),
            _ => None,
        };
        if let (Some(command_id), Some(message_id)) = (command_id, message_id) {
            for previous in chain.iter().take(chain.len().saturating_sub(1)) {
                let doc = self.open(previous)?;
                if doc.doc.read_queue()?.iter().any(|row| row.id == message_id)
                    || doc.doc.read_entries()?.iter().any(|entry| entry.id == message_id)
                    || doc.doc.read_commands()?.iter().any(|entry| command_payload_message_id(&entry.payload) == Some(message_id))
                { return Ok(command_id.into()); }
            }
        }
        match command_id {
            Some(id) => self.queue_command_from_sender(target, id, payload, transfers, source_chat_id),
            None => {
                self.refuse_unstarted_role_chat(target)?;
                self.queue_command_inner(target, new_id(), payload, transfers, source_chat_id)
                    .map(|(id, _)| id)
            }
        }
    }

    pub(crate) fn committed_handoff_chain(&self, chat_id: &str) -> Result<Vec<String>, EngineError> {
        let workspace = self.workspace().ok_or_else(|| EngineError::Other("workspace unavailable during send".into()))?;
        let chats = workspace.read_chats()?;
        let mut chain = vec![chat_id.to_owned()];
        loop {
            let current = chain.last().expect("source exists");
            let Some(chat) = chats.iter().find(|chat| &chat.id == current) else {
                // A document can exist without a registry row (for example,
                // a device-routed or document-only session). Preserve that
                // existing send path when there is no known handoff at all.
                // A missing destination after following a handoff stays an error.
                if chain.len() == 1 { break; }
                return Err(EngineError::Other("Manager handoff destination is unavailable; retry".into()));
            };
            // A standing role's successor, the one a terminal hand-off of any
            // other chat recorded on the chat itself, or the worker a
            // successful swap started in its place.
            let marker = chat.standing_role_successor.clone().or_else(|| workspace.superseded_by(current))
                .or_else(|| crate::credit_fallback::worker_swap_completed_to(workspace, current));
            let Some(next) = marker.as_deref() else { break; };
            if chain.iter().any(|id| id == next) { return Err(EngineError::Other("Manager handoff chain is cyclic".into())); }
            let successor = chats.iter().find(|candidate| candidate.id == next)
                .ok_or_else(|| EngineError::Other("Manager handoff destination is not ready; retry".into()))?;
            if successor.standing_role_provisional().is_some() { return Err(EngineError::Other("Manager handoff is not complete; retry".into())); }
            chain.push(next.to_owned());
        }
        Ok(chain)
    }

    /// Move the user messages still queued on a handed-off predecessor to the
    /// chat that holds its role now, so a message that reached the old chat
    /// after the host's last queue check (another device's late sync, a send
    /// that raced a manual hand-off, a row left across a restart) is answered
    /// once by the successor instead of being run on, or stranded in, a chat
    /// nobody reads.
    ///
    /// Each row keeps its id on the successor, so a client retry of the same
    /// send (which follows the chain by that id) finds it there, a replay after
    /// a crash adds nothing, and the hand-off's own operation id plays no part.
    /// The successor's row is written before the predecessor's is removed.
    /// A row held for an open edit or a review is left alone (it fails closed
    /// exactly as on any chat) and the successor is told it exists.
    ///
    /// A worker a swap replaced counts as handed off once the swap succeeded
    /// (its successor started): its rows follow the work the same way. Before
    /// that, or after a refused, cancelled or failed swap, it keeps its queue.
    ///
    /// Call with `handle`'s drain lock held. `delivered` is `Some` only for the
    /// owner of a credit hand-off's intent: those ids already went into the
    /// successor's first prompt, so they are dropped, not forwarded again.
    pub(crate) async fn forward_queue_to_successor(
        &self, handle: &ChatDocHandle, delivered: Option<&[String]>,
    ) -> QueueForward {
        let source = handle.chat_id.as_str();
        // Every drain of every chat passes here: one row lookup rules out the
        // chats no role ever left before the chain is read.
        let mut swapped = false;
        let superseded = self.workspace().is_some_and(|workspace| {
            workspace.superseded_by(source).is_some()
                || workspace.chat(source).ok().flatten()
                    .is_some_and(|chat| chat.is_standing_role_predecessor() && chat.standing_role_provisional().is_none())
                || {
                    swapped = crate::credit_fallback::worker_swap_completed_to(workspace, source).is_some();
                    swapped
                }
        });
        if !superseded {
            return QueueForward::NotHandedOff;
        }
        let rows = match handle.doc.read_queue() {
            Ok(rows) => rows,
            Err(error) => {
                tracing::warn!(chat = %source, %error, "reading a handed-off chat's queue failed");
                return QueueForward::Retry;
            }
        };
        let mine: Vec<QueuedMessage> = rows.into_iter().filter(|row| self.is_forwardable_row(source, row)).collect();
        // Before the chain is read: most drains of a predecessor find nothing.
        if mine.is_empty() {
            return QueueForward::Done;
        }
        if let Some(sessions) = self.sessions() {
            let tokens = sessions.agent_tokens();
            // An automatic hand-off's intent owns its source until it settles
            // (a credit one carries the queue itself); the owner kicks us after.
            let owned = delivered.is_none()
                && tokens.pending_handoffs.automatic_intents().iter().any(|intent| intent.source == source);
            if owned || tokens.manager_status().test_hook("handoff_queue_forward", source) {
                tracing::debug!(chat = %source, rows = mine.len(), "queue forward held by a pending automatic hand-off");
                return QueueForward::Held;
            }
        }
        // A superseded chat has a successor even when the registry cannot show
        // it yet, so a broken chain waits (rows stay visible and queued).
        let Ok(chain) = self.committed_handoff_chain(source) else {
            tracing::debug!(chat = %source, "queue forward retries: the hand-off chain cannot be read");
            return QueueForward::Retry;
        };
        let Some(target) = chain.last().filter(|_| chain.len() > 1) else {
            tracing::debug!(chat = %source, "queue forward retries: no committed successor yet");
            return QueueForward::Retry;
        };
        let Ok(target_handle) = self.open(target) else { return QueueForward::Retry };
        // Source before successor: the order every send across a hand-off takes.
        let _target = target_handle.drain_lock.lock().await;
        // Behind the successor's own first message, so it cannot run before
        // the hand-off summary does.
        if target_handle.doc.read_commands()
            .map_or(true, |commands| commands.iter().any(|command| command.status == SessionCommandStatus::Pending))
        {
            lock(&self.inner.forward_waiters).entry(target.clone()).or_default().insert(source.to_owned());
            tracing::debug!(chat = %source, successor = %target, "queue forward waits for the successor's pending command");
            self.test_hook("queue_forward_waits", source);
            return QueueForward::Retry;
        }
        // The queue may have changed (a synced edit, a new gate) while this
        // waited for the successor: act on the rows as they are now.
        let mine: Vec<QueuedMessage> = match handle.doc.read_queue() {
            Ok(rows) => rows.into_iter().filter(|row| self.is_forwardable_row(source, row)).collect(),
            Err(error) => {
                tracing::warn!(chat = %source, %error, "reading a handed-off chat's queue failed");
                return QueueForward::Retry;
            }
        };
        let reached = match self.reached_message_ids(&chain[1..]) {
            Ok(ids) => ids,
            Err(error) => {
                tracing::warn!(chat = %source, %error, "could not check the successor for forwarded messages");
                return QueueForward::Retry;
            }
        };
        let previous = if swapped { "worker this chat replaced" } else { "previous Manager" };
        let mut outcome = QueueForward::Done;
        // Some id moved here is the successor's own (written now, or by an
        // earlier attempt or a client retry that may not be saved yet).
        let mut needs_save = false;
        let mut moved: Vec<String> = Vec::new();
        for row in mine {
            // Carried by the intent: already in the successor's first prompt, so
            // dropped from the source whatever its gate says.
            if delivered.is_some_and(|ids| ids.contains(&row.id)) {
                moved.push(row.id);
                continue;
            }
            // A held note goes on as a held note with its own id: a gated push
            // that neither revives nor interrupts the successor.
            if is_held_row(&row) {
                if !reached.contains(&row.id) {
                    if let Err(error) = target_handle.doc.push_queued(&row) {
                        tracing::warn!(chat = %source, %error, "a held message could not be forwarded to the successor yet");
                        outcome = QueueForward::Retry;
                        continue;
                    }
                    target_handle.publish_queue();
                }
                needs_save = true;
                moved.push(row.id);
                continue;
            }
            if row.delivery_gate.is_some() {
                let notice = mast_proto::derive_id(&format!("{source}:{}", row.id), "handoff-queue-held");
                let text = format!(
                    "[Mast system message: a message queued for the {previous} (chat {source}) is waiting on an open edit or review there, so it was not sent here. It is sent here once that is finished there.]");
                if let Err(error) = target_handle.write_system_notice(&notice, &text, now_ms()) {
                    tracing::warn!(chat = %source, %error, "could not tell the successor about a held message");
                }
                continue;
            }
            // The id the credit hand-off used before rows kept theirs.
            let legacy = mast_proto::derive_id(&format!("{source}:{}", row.id), "credit-fallback-carry");
            if !reached.contains(&row.id) && !reached.contains(&legacy) {
                let mut text = format!(
                    "A message was sent to the {previous} (chat {source}) and it never read it. Answer it now:\n{}",
                    row.text);
                if !row.attachments.is_empty() {
                    text.push_str(&format!(
                        "\n({} attachment(s) stayed in chat {source}; their files are at: {})",
                        row.attachments.len(), row.attachments.join(", ")));
                }
                // The row keeps its origin across the hand-off: a message the
                // user typed to the previous Manager is still the user's.
                let origin = if row.source_chat_id.is_some() { mast_proto::TurnOrigin::Agent } else { row.origin };
                if let Err(error) = self.queue_message_inner(
                    target, &text, Vec::new(), row.hold_for_turn_end, true, Some(&row.id), None, origin,
                ) {
                    tracing::warn!(chat = %source, %error, "a queued message could not be forwarded to the successor yet");
                    outcome = QueueForward::Retry;
                    continue;
                }
            }
            needs_save = true;
            moved.push(row.id);
        }
        // The successor's copy must be on disk before the source's row goes,
        // or a crash between the two saves loses the message.
        if needs_save && let Err(error) = self.persist_open_chat_now(&target_handle) {
            tracing::warn!(chat = %source, %error, "the successor could not save a forwarded message yet");
            return QueueForward::Retry;
        }
        tracing::debug!(chat = %source, successor = %target, moved = ?moved, "queue forwarded to the successor");
        for id in moved {
            if let Err(error) = self.remove_queued_row(handle, &id) {
                tracing::warn!(chat = %source, %error, "a forwarded message could not be removed from the previous chat yet");
                outcome = QueueForward::Retry;
            }
        }
        outcome
    }

    /// A row a person (or an agent relaying for one) put in the queue, as
    /// opposed to Mast's own rows (status nudges, side-chat context, wakes).
    fn is_forwardable_row(&self, chat_id: &str, row: &QueuedMessage) -> bool {
        let turns = &self.inner.event_turns;
        !row.text.starts_with(mast_proto::SYSTEM_MESSAGE_PREFIX)
            && !turns.is_event_message(&row.id)
            && !turns.is_discarded_message(chat_id, &row.id)
            && !turns.is_final_handback_message(chat_id, &row.id)
    }

    /// Every message id already in, claimed for delivery by, or run on, one of
    /// `chats`.
    fn reached_message_ids(&self, chats: &[String]) -> Result<HashSet<String>, EngineError> {
        let mut ids = HashSet::new();
        for chat in chats {
            let handle = self.open(chat)?;
            ids.extend(handle.doc.read_queue()?.into_iter().map(|row| row.id));
            ids.extend(handle.doc.read_entries()?.into_iter().map(|entry| entry.id));
            // A rejected send delivered nothing, so it does not count.
            ids.extend(handle.doc.read_commands()?.iter()
                .filter(|command| matches!(command.status, SessionCommandStatus::Pending | SessionCommandStatus::Applied))
                .filter_map(|command| command_payload_message_id(&command.payload).map(str::to_owned)));
            // Taken for delivery and not yet landed: its recovery restores it
            // behind its own gate, so a second copy would run it twice.
            ids.extend(handle.doc.delivery_claims()?.into_iter().map(|claim| claim.item.id));
        }
        Ok(ids)
    }

    /// Run `chat_id`'s queue drain soon (a no-op unless this device hosts it):
    /// right after a hand-off commits or settles, which is when a predecessor's
    /// leftover messages become the successor's.
    pub(crate) fn forward_handed_off_queue_soon(&self, chat_id: &str) {
        let host = self.clone();
        let chat = chat_id.to_owned();
        self.spawn_worker(async move {
            if !host.is_host(&chat) {
                return;
            }
            if let Ok(handle) = host.open(&chat) {
                host.drain_queue(&handle).await;
            }
        });
    }

    /// End the running turn of a chat a hand-off ended, move the children left
    /// under it to the successor, and send what is queued on it there. It is
    /// the same interrupt a user's Stop uses, so a Stop racing it leaves one
    /// terminal turn. With no live run it only repeats the other two steps,
    /// which makes it safe to call again (a replay, a restart sweep).
    pub(crate) async fn end_handed_off_turn(&self, chat_id: &str) {
        if !self.is_host(chat_id) {
            return;
        }
        let (Some(sessions), Ok(handle)) = (self.sessions(), self.open(chat_id)) else {
            return;
        };
        if let Err(error) = self.interrupt_and_pause_queue(&sessions, &handle).await {
            tracing::warn!(chat = %chat_id, %error, "could not end a handed-off chat's turn");
        }
        if let Some(workspace) = self.workspace() {
            workspace.repair_stale_parent_chats();
        }
        self.forward_handed_off_queue_soon(chat_id);
    }

    /// Keep `chat_id`'s pending commands from running until the returned guard
    /// is dropped, which also runs the chat's drain. Taken for a hand-off's
    /// successor before its first turn is queued, to cover the window until the
    /// hand-off commits (the registry holds it from then on).
    pub(crate) fn hold_first_dispatch(&self, chat_id: &str) -> FirstDispatchHold {
        *lock(&self.inner.first_dispatch_holds).entry(chat_id.to_owned()).or_insert(0) += 1;
        FirstDispatchHold { host: self.clone(), chat: chat_id.to_owned() }
    }

    /// Whether `chat_id`'s turns wait for a hand-off's predecessor to stop: the
    /// in-memory guard of the window before the commit, or the registry's wait
    /// after it (which asks for the stop, so every path that ended a chat
    /// confirms it, and a restart picks it up again).
    fn first_turn_held(&self, chat_id: &str) -> bool {
        if lock(&self.inner.first_dispatch_holds).contains_key(chat_id) {
            return true;
        }
        if let Some(pending) = self.workspace().and_then(|workspace| workspace.pending_manager_handoff_to(chat_id))
            && self.sessions().is_some_and(|sessions| !sessions.agent_tokens().pending_handoffs
                .automatic_successor(&pending.from_chat_id, &pending.operation_id))
        {
            return true;
        }
        if let Some(from) = self.workspace().and_then(|workspace| workspace.hand_off_awaiting_stop(chat_id)) {
            self.confirm_handed_off_stopped_soon(&from);
            return true;
        }
        false
    }

    /// Run `chat_id`'s command drain soon.
    fn kick_command_drain(&self, chat_id: &str) {
        let host = self.clone();
        let chat = chat_id.to_owned();
        self.spawn_worker(async move {
            if let Ok(handle) = host.open(&chat) {
                host.drain_commands(&handle).await;
            }
        });
    }

    /// Whether this device hosts the chat, strictly: its row exists and names
    /// this device. Only the host can know the chat has stopped, so another
    /// device, an unknown chat and a row that cannot be read are never asked.
    fn hosts_handed_off_chat(&self, chat_id: &str) -> bool {
        self.workspace().is_some_and(|workspace| workspace.hosted_here(chat_id))
    }

    /// Whether a handed-off chat is gone: its run has settled (the interrupt
    /// reports only after the harness tore the turn down) and no Mast tool call
    /// it admitted is still running, since such a call runs in the engine's
    /// handler apart from the run and can still write.
    fn handed_off_chat_stopped(&self, chat_id: &str) -> bool {
        self.sessions().is_some_and(|sessions| {
            !sessions.turn_in_flight(chat_id) && sessions.agent_tokens().calls_in_flight(chat_id) == 0
        })
    }

    /// End a handed-off chat's turn and keep trying, with a growing pause, until
    /// it is confirmed stopped; then record that durably and let its
    /// successor's turns run. There is no timeout: refusing new calls does not
    /// stop a tool call or write already in flight, so the successor waits for
    /// the stop however long it takes. One loop runs per chat.
    pub(crate) async fn confirm_handed_off_stopped(&self, chat_id: &str) {
        // Only the predecessor's host confirms or records its stop: another
        // device's sweep must not release the successor on a guess.
        if !self.hosts_handed_off_chat(chat_id) {
            return;
        }
        if !lock(&self.inner.stopping).insert(chat_id.to_owned()) {
            // Another loop owns the confirmation: return once it is done.
            while lock(&self.inner.stopping).contains(chat_id) {
                tokio::time::sleep(std::time::Duration::from_millis(20)).await;
            }
            return;
        }
        let (mut delay, cap) = if self.test_hook("handoff_short_bound", chat_id) {
            (std::time::Duration::from_millis(20), std::time::Duration::from_millis(20))
        } else {
            (STOP_RETRY_BASE, STOP_RETRY_CAP)
        };
        let mut failed = 0u32;
        loop {
            // The host can change while this waits (a sync, a host move).
            if !self.hosts_handed_off_chat(chat_id) {
                lock(&self.inner.stopping).remove(chat_id);
                // Test seam: the confirmation left because this device does not host the chat.
                self.test_hook("handoff_not_host", chat_id);
                return;
            }
            // Test seam: an interrupt that does not take effect.
            if !self.test_hook("handoff_interrupt_stall", chat_id) {
                self.end_handed_off_turn(chat_id).await;
            }
            if self.handed_off_chat_stopped(chat_id) {
                let recorded = match self.workspace() {
                    Some(workspace) => match workspace.mark_hand_off_stopped(chat_id) {
                        Ok(_) => workspace.persist_registry_now().map_err(|error| {
                            tracing::warn!(chat = %chat_id, %error, "could not save a handed-off chat's stop");
                        }).is_ok(),
                        Err(error) => {
                            tracing::warn!(chat = %chat_id, %error, "could not record a handed-off chat's stop");
                            false
                        }
                    },
                    None => false,
                };
                if recorded {
                    break;
                }
            }
            failed += 1;
            // Not stopping is never silent: the successor's transcript says why it waits.
            if failed == 5
                && let Some(successor) = self.workspace().and_then(|workspace| workspace.superseded_by(chat_id))
                && let Ok(handle) = self.open(&successor)
            {
                let id = mast_proto::derive_id(&format!("{chat_id}:{successor}"), "handoff-stop-wait");
                let text = format!(
                    "[Mast system message: the previous chat ({chat_id}) was handed off to this one but has not stopped yet, so this chat's first turn is waiting. Mast keeps trying to stop it and starts this chat once it has. To unblock it sooner, stop that chat's agent process (or its running tool), or restart Mast, which ends its turn.]");
                if let Err(error) = handle.write_system_notice(&id, &text, now_ms()) {
                    tracing::warn!(chat = %chat_id, %error, "could not tell the successor it is waiting");
                }
            }
            tokio::time::sleep(delay).await;
            delay = (delay * 2).min(cap);
        }
        lock(&self.inner.stopping).remove(chat_id);
        if let Some(successor) = self.workspace().and_then(|workspace| workspace.superseded_by(chat_id)) {
            self.kick_command_drain(&successor);
        }
    }

    /// After takeover, a successor's first turn whose command was rejected (it
    /// could not start) is issued again on the successor, a few times with a
    /// growing pause. Nothing here touches the predecessor, which never runs
    /// again whatever becomes of the successor's turn.
    pub(crate) async fn retry_rejected_first_turn(&self, chat_id: &str, message_id: &str) {
        // One re-issuer per chat: the sweep's re-drive skips it while this runs.
        if !lock(&self.inner.first_turn_retries).insert(chat_id.to_owned()) {
            return;
        }
        self.retry_rejected_first_turn_inner(chat_id, message_id).await;
        lock(&self.inner.first_turn_retries).remove(chat_id);
    }

    async fn retry_rejected_first_turn_inner(&self, chat_id: &str, message_id: &str) {
        const RETRIES: u64 = 3;
        for attempt in 1..=RETRIES {
            let waited = std::time::Instant::now();
            let rejected = loop {
                match self.message_command_state(chat_id, message_id) {
                    Ok((Some(entry), false)) => match entry.status {
                        SessionCommandStatus::Pending => {
                            if waited.elapsed() > std::time::Duration::from_secs(60) {
                                return;
                            }
                            tokio::time::sleep(std::time::Duration::from_millis(200)).await;
                        }
                        SessionCommandStatus::Rejected | SessionCommandStatus::Expired => break true,
                        _ => break false,
                    },
                    _ => break false,
                }
            };
            if !rejected {
                return;
            }
            // Test seam: hold the retry, as a restart before it would.
            while self.test_hook("retry_first_turn_stall", chat_id) {
                tokio::time::sleep(std::time::Duration::from_millis(10)).await;
            }
            if let Err(error) = self.retry_delivery_of(chat_id, Some(message_id)) {
                tracing::warn!(chat = %chat_id, %error, "could not retry a hand-off successor's first turn");
                return;
            }
            tokio::time::sleep(std::time::Duration::from_secs(attempt)).await;
        }
    }

    /// The same retry, driven from what the session doc says instead of from
    /// the launch task that a restart would have lost. It covers only the
    /// hand-off's own first turn, the earliest turn command of the successor:
    /// when that attempt was rejected or expired, its message never landed and
    /// no newer attempt exists, it is issued again. Any other dead message of
    /// the chat is the user's to retry. Skipped while the launch task's retry
    /// of this chat runs, so the two never both mint an attempt. A message that
    /// landed is left alone, and the processed ledger keeps one run per
    /// command, so the first turn runs once however many times this is called.
    pub(crate) fn redrive_undelivered_first_turn(&self, chat_id: &str) {
        if !lock(&self.inner.first_turn_retries).insert(chat_id.to_owned()) {
            return;
        }
        self.redrive_undelivered_first_turn_inner(chat_id);
        lock(&self.inner.first_turn_retries).remove(chat_id);
    }

    fn redrive_undelivered_first_turn_inner(&self, chat_id: &str) {
        let Ok(handle) = self.open(chat_id) else { return };
        let (Ok(commands), Ok(entries)) = (handle.doc.read_commands(), handle.doc.read_entries()) else { return };
        let turn_message = |command: &SessionCommandEntry| match &command.payload {
            SessionCommandPayload::Run { message_id, .. }
            | SessionCommandPayload::RunWithInstructions { message_id, .. } => Some(message_id.clone()),
            _ => None,
        };
        // The first turn is the message of the earliest turn command.
        let Some(first) = commands.iter().filter(|command| turn_message(command).is_some()).min_by_key(|command| command.issued_at) else {
            return;
        };
        let Some(message) = turn_message(first) else { return };
        let dead = commands.iter().any(|command| {
            turn_message(command).as_deref() == Some(message.as_str())
                && matches!(command.status, SessionCommandStatus::Rejected | SessionCommandStatus::Expired)
                && command.resolution.as_deref() != Some(Self::UNAUTHORIZED_FIRST_MESSAGE)
        });
        // The latest attempt for the message speaks for it: a newer live one is not dead.
        let live = commands.iter().any(|command| {
            turn_message(command).as_deref() == Some(message.as_str())
                && matches!(command.status, SessionCommandStatus::Pending | SessionCommandStatus::Applied)
        });
        let landed = entries.iter().any(|entry| entry.id == message);
        if dead && !live && !landed && let Err(error) = self.retry_delivery_of(chat_id, Some(&message)) {
            tracing::warn!(chat = %chat_id, %error, "could not re-drive a hand-off successor's first turn");
        }
    }

    /// [`Self::confirm_handed_off_stopped`] on its own task.
    pub(crate) fn confirm_handed_off_stopped_soon(&self, chat_id: &str) {
        if lock(&self.inner.stopping).contains(chat_id) {
            return;
        }
        let host = self.clone();
        let chat = chat_id.to_owned();
        self.spawn_worker(async move { host.confirm_handed_off_stopped(&chat).await });
    }

    /// [`Self::end_handed_off_turn`] detached from the caller: the hand-off's
    /// own tool call may belong to the chat being ended, and ending its run
    /// drops that call, so nothing here may run inside the request.
    pub(crate) fn end_handed_off_turn_soon(&self, chat_id: &str) {
        let host = self.clone();
        let chat = chat_id.to_owned();
        self.spawn_worker(async move { host.end_handed_off_turn(&chat).await });
    }

    /// Try the forward again after a message could not be moved: one pending
    /// retry per chat, waiting 1s, 2s, 4s and so on up to a minute while it
    /// keeps failing (the row stays queued and visible meanwhile).
    /// The fallback when no kick comes (`forward_waiters`): capped low, so a
    /// lost kick delays the rows by seconds and never strands them.
    fn retry_queue_forward_later(&self, handle: &Arc<ChatDocHandle>) {
        const MAX_DELAY_SECS: u64 = 8;
        if self.test_hook("no_forward_backoff", &handle.chat_id)
            || handle.forward_retry_armed.swap(true, Ordering::AcqRel)
        {
            return;
        }
        let attempt = handle.forward_failures.fetch_add(1, Ordering::AcqRel).min(3);
        let delay = std::time::Duration::from_secs((1u64 << attempt).min(MAX_DELAY_SECS));
        tracing::debug!(chat = %handle.chat_id, ?delay, "queue forward retry armed");
        let host = self.clone();
        let handle = handle.clone();
        self.spawn_worker(async move {
            tokio::time::sleep(delay).await;
            handle.forward_retry_armed.store(false, Ordering::Release);
            host.drain_queue(&handle).await;
        });
    }

    /// After a restart a predecessor's chat may never be opened again, so its
    /// leftover messages would wait for a change that never comes. Soon after
    /// start, open the few most recent predecessors of each role this device
    /// hosts (the registry may still be syncing, hence a few rounds); opening
    /// runs the chat's drain, which forwards what it finds.
    fn spawn_handoff_queue_sweep(&self) {
        const FIRST: std::time::Duration = std::time::Duration::from_secs(2);
        const ROUND: std::time::Duration = std::time::Duration::from_secs(15);
        const ROUNDS: usize = 5;
        const RECENT: usize = 3;
        const MAX_ENDED: usize = 50;
        const RECENT_SUCCESSORS: usize = 20;
        let host = self.clone();
        self.spawn_worker(async move {
            let mut opened: HashSet<String> = HashSet::new();
            let mut delay = FIRST;
            for _ in 0..ROUNDS {
                tokio::time::sleep(delay).await;
                delay = ROUND;
                // Without sessions an open's drain does nothing yet.
                let Some(workspace) = host.workspace().filter(|_| host.sessions().is_some()) else { continue };
                let mut candidates: Vec<String> = workspace.standing_roles().iter()
                    .flat_map(|role| role.predecessors().iter().rev().take(RECENT).cloned())
                    .collect();
                // Other chats a terminal hand-off ended (their queues forward).
                candidates.extend(
                    workspace.read_chats().unwrap_or_default().into_iter()
                        .filter(|chat| workspace.superseded_by(&chat.id).is_some())
                        .map(|chat| chat.id)
                        .take(MAX_ENDED),
                );
                // A run a restart left behind is ended, not resumed, and its
                // successor stays held until that is recorded: every chat a
                // hand-off ended whose stop is not recorded yet, however many.
                for chat in workspace.hand_off_stops_pending() {
                    host.confirm_handed_off_stopped_soon(&chat);
                }
                for chat in candidates {
                    if opened.contains(&chat) || !host.is_host(&chat) {
                        continue;
                    }
                    if let Ok(handle) = host.open(&chat) {
                        opened.insert(chat);
                        host.drain_queue(&handle).await;
                    }
                }
                // A successor whose first turn was rejected before a restart is issued
                // again from the session doc: the launch task that would have is gone.
                for successor in workspace.recent_terminal_hand_off_successors(RECENT_SUCCESSORS) {
                    if host.is_host(&successor) {
                        host.redrive_undelivered_first_turn(&successor);
                    }
                }
                // Test seam: a round of the sweep finished.
                host.test_hook("handoff_sweep_round", "");
            }
        });
    }

    /// [`Self::queue_command`] with a caller-derived command id (the Work
    /// Outline launch workflow derives it from its `operationId`).
    /// Idempotent by id: when an entry with `command_id` already exists the
    /// call writes nothing and returns `false`.
    pub fn queue_command_with_id(
        &self,
        chat_id: &str,
        command_id: &str,
        payload: SessionCommandPayload,
    ) -> Result<bool, EngineError> {
        self.refuse_unstarted_role_chat(chat_id)?;
        self.queue_launch_command_with_id(chat_id, command_id, payload)
    }

    /// [`Self::queue_command_with_id`] for a standing role's own first launch,
    /// the one sender a provisional Manager chat accepts. Every other caller
    /// goes through the guarded entry point.
    pub(crate) fn queue_launch_command_with_id(
        &self,
        chat_id: &str,
        command_id: &str,
        payload: SessionCommandPayload,
    ) -> Result<bool, EngineError> {
        let handle = self.open(chat_id)?;
        if handle
            .doc
            .read_commands()?
            .iter()
            .any(|c| c.id == command_id)
        {
            return Ok(false);
        }
        self.queue_command_inner(chat_id, command_id.to_owned(), payload, Vec::new(), None)
            .map(|(_, appended)| appended)
    }

    /// Whether the chat has the first-turn command `command_id` (a Run, with
    /// or without instructions), queued or applied.
    pub fn has_launch_command(&self, chat_id: &str, command_id: &str) -> Result<bool, EngineError> {
        let handle = self.open(chat_id)?;
        Ok(handle.doc.read_commands()?.iter().any(|c| {
            c.id == command_id
                && matches!(
                    c.payload,
                    SessionCommandPayload::Run { .. }
                        | SessionCommandPayload::RunWithInstructions { .. }
                )
        }))
    }

    /// Persist the chat's session doc now and report whether it reached
    /// disk, unlike the debounced save, which logs failures and retries. A
    /// caller that must not act on a queued command until it survives a
    /// restart (a standing role's first message) calls this first.
    pub fn persist_chat_now(&self, chat_id: &str) -> Result<(), EngineError> {
        self.persist_open_chat_now(self.open(chat_id)?.as_ref())
    }

    fn persist_open_chat_now(&self, handle: &ChatDocHandle) -> Result<(), EngineError> {
        if let Some(persistence) = &handle.persistence {
            let generation = persistence.generation();
            persistence.flush_sync();
            return if persistence.has_saved(generation) {
                Ok(())
            } else {
                Err(EngineError::Other(
                    "the chat could not be saved to disk".into(),
                ))
            };
        }
        let bytes = handle
            .doc
            .export_snapshot()
            .map_err(|e| EngineError::Other(format!("snapshot export failed: {e}")))?;
        self.inner
            .store
            .save_snapshot(&handle.chat_id, &bytes)
            .map_err(|e| EngineError::Other(format!("snapshot save failed: {e}")))?;
        handle.snapshot_bytes.store(bytes.len(), Ordering::Relaxed);
        Ok(())
    }

    /// Retry without waiting on a chat whose queue is already in use.
    pub(crate) fn retry_queued_steer_recoveries(&self) {
        let Some(sessions) = self.sessions() else { return; };
        for chat_id in sessions.queued_steer_recovery_chats() {
            if !self.is_host(&chat_id) {
                continue;
            }
            let handle = match self.open(&chat_id) {
                Ok(handle) => handle,
                Err(error) => {
                    tracing::warn!(chat = %chat_id, %error, "opening queue for steer recovery failed");
                    continue;
                }
            };
            if let Ok(_drain) = handle.drain_lock.try_lock() {
                self.recover_queued_steers(&handle, &sessions);
            }
        }
    }

    /// Called with drain_lock held. Every row stays reserved by the engine
    /// through a successful flush, including any rows inserted by a failed
    /// attempt. A retry can continue a partial batch without moving rows.
    pub(crate) fn recover_queued_steers(&self, handle: &ChatDocHandle, sessions: &SessionsEngine) -> bool {
        let chat_id = &handle.chat_id;
        let rows = sessions.queued_steer_recovery(chat_id);
        let Some(first) = rows.first() else { return true; };
        if let Err(error) = self.persist_steers_for_review(handle, &rows, sessions) {
            tracing::warn!(chat = %chat_id, %error, "queued steer recovery will retry");
            let notice_id = mast_proto::derive_id(&first.item.id, "queued-steer-recovery-failed");
            let _ = handle.write_system_notice(
                &notice_id,
                "[Mast system message: saving queued messages for review failed. Mast is holding the messages and will retry saving them.]",
                now_ms(),
            );
            return false;
        }
        sessions.finish_queued_steer_recovery(chat_id);
        for row in rows {
            self.note_dispatch_failed(chat_id, &row.item.id);
        }
        handle.publish_queue();
        true
    }

    fn persist_steers_for_review(
        &self,
        handle: &ChatDocHandle,
        rows: &[crate::sessions::QueuedSteer],
        sessions: &SessionsEngine,
    ) -> Result<(), EngineError> {
        let tokens = sessions.agent_tokens();
        let tracker = tokens.manager_status();
        // Insert at the head in reverse order so the original delivery order
        // precedes messages which were queued later. Existing rows from a
        // partial attempt are only accepted if their recovery inputs match.
        for entry in rows.iter().rev() {
            let mut item = entry.item.clone();
            item.delivery_gate = Some(self.steer_recovery_gate(&item, steer_recovery_lease(&item.id)));
            handle.doc.restore_queued_for_review(0, &item, entry.pin.as_ref(), entry.reset_confirmed)?;
            if tracker.test_hook("queued_steer_recovery_row", &handle.chat_id) {
                return Err(EngineError::Other("injected partial steer recovery failure".into()));
            }
        }
        if tracker.test_hook("queued_steer_recovery_flush", &handle.chat_id) {
            return Err(EngineError::Other("injected steer recovery flush failure".into()));
        }
        self.persist_open_chat_now(handle)
    }

    fn steer_recovery_gate(&self, item: &QueuedMessage, lease: String) -> QueueDeliveryGate {
        QueueDeliveryGate::ReviewRequired {
            previous_lease_id: lease,
            owner_device_id: self.inner.config.device_id.clone(),
            since_ms: item.issued_at,
            base_text_hash: queue_text_hash(&item.text),
        }
    }

    fn review_after_queue_edit_expires(
        &self, item: &QueuedMessage, lease: &str, owner: &str, base_text_hash: &str,
    ) -> QueueDeliveryGate {
        if is_steer_recovery_lease(lease) {
            // The expired lease cannot authorize a later send. A new review
            // must acquire its own generation.
            return self.steer_recovery_gate(item, steer_recovery_lease(&new_id()));
        }
        QueueDeliveryGate::ReviewRequired {
            previous_lease_id: lease.to_owned(),
            owner_device_id: owner.to_owned(),
            since_ms: now_ms(),
            base_text_hash: base_text_hash.to_owned(),
        }
    }

    fn with_queue_row_available<T>(
        &self, chat_id: &str, id: &str, operation: impl FnOnce() -> Result<T, EngineError>,
    ) -> Result<T, EngineError> {
        match self.sessions() {
            Some(sessions) => sessions.with_queue_row_available(chat_id, id, operation),
            None => operation(),
        }
    }

    fn require_no_queue_recovery(&self, chat_id: &str) -> Result<(), EngineError> {
        if self.sessions().is_some_and(|sessions| sessions.has_queued_steer_recovery(chat_id)) {
            return Err(EngineError::Other("Queued messages are still being recovered for review".into()));
        }
        Ok(())
    }

    /// The latest command attempt carrying the user message `message_id`
    /// (a Run, an instruction-bearing Run, or a Steer), plus whether the
    /// message already landed in the transcript.
    pub fn message_command_state(
        &self,
        chat_id: &str,
        message_id: &str,
    ) -> Result<(Option<SessionCommandEntry>, bool), EngineError> {
        let handle = self.open(chat_id)?;
        let landed = handle
            .doc
            .read_entries()?
            .iter()
            .any(|entry| entry.id == message_id);
        let latest = handle
            .doc
            .read_commands()?
            .into_iter().rfind(|c| match &c.payload {
                SessionCommandPayload::Run { message_id: m, .. }
                | SessionCommandPayload::RunWithInstructions { message_id: m, .. }
                | SessionCommandPayload::AutoMessage { message_id: m, .. } => {
                    m == message_id
                }
                SessionCommandPayload::Steer { message_id: m, .. } => {
                    m.as_deref() == Some(message_id)
                }
                _ => false,
            });
        Ok((latest, landed))
    }

    /// The held queue row with `message_id`, if one is still waiting. A send
    /// retried through another path uses this to find its own earlier row.
    pub fn queued_message(
        &self,
        chat_id: &str,
        message_id: &str,
    ) -> Result<Option<QueuedMessage>, EngineError> {
        let handle = self.open(chat_id)?;
        Ok(handle.doc.read_queue()?.into_iter().find(|row| row.id == message_id))
    }

    fn queue_command_inner(
        &self,
        chat_id: &str,
        id: String,
        payload: SessionCommandPayload,
        transfers: Vec<crate::uploads::AttachmentTransfer>,
        source_chat_id: Option<String>,
    ) -> Result<(String, bool), EngineError> {
        let handle = self.open(chat_id)?;
        let now = now_ms();
        let based_on = handle.doc.read_entries()?.last().map(|m| CommandBasedOn {
            turn_id: Some(m.id.clone()),
            frontier: None,
        });
        if matches!(payload, SessionCommandPayload::Run { .. }
            | SessionCommandPayload::RunWithInstructions { .. }
            | SessionCommandPayload::Steer { .. })
        {
            self.preflight_manager_host(chat_id)?;
        }
        let payload = self.capture_selected_revision(chat_id, payload)?;
        let is_message = matches!(
            payload,
            SessionCommandPayload::Run { .. }
                | SessionCommandPayload::RunWithInstructions { .. }
                | SessionCommandPayload::Steer { .. }
                | SessionCommandPayload::AutoMessage { .. }
        );
        self.preflight_instruction_command(chat_id, &payload)?;
        if matches!(payload, SessionCommandPayload::AutoMessage { .. })
            && let Some(host_id) = self.remote_host_for(chat_id)
        {
            let supported = self.workspace().and_then(|ws| ws.read_devices().ok())
                .and_then(|devices| devices.into_iter().find(|device| device.id == host_id))
                .is_some_and(|device| device.capabilities.iter().any(|capability|
                    capability == mast_proto::capabilities::AUTO_MESSAGE_V1));
            if !supported {
                return Err(EngineError::Other(format!(
                    "chat host {host_id} does not support automatic message delivery; update the host and retry"
                )));
            }
        }
        let entry = SessionCommandEntry {
            id: id.clone(),
            payload,
            issued_by: self.inner.config.device_id.clone(),
            issued_at: now,
            based_on,
            expires_at: Some(now + COMMAND_DEFAULT_TTL_MS),
            status: SessionCommandStatus::Pending,
            resolution: None,
            source_chat_id,
        };
        // Sending a message revives an archived chat: the user is acting in it
        // again, so the LWW row flips back to active on every device. Best-
        // effort — the command itself is durable regardless. This must come
        // before the command lands in the doc: the chat task drains it at once,
        // and work item assignment refuses an archived chat, so a drain that won
        // the race ran the revived chat without a work item. A re-send of a
        // command already in the doc revives nothing.
        let already_queued = is_message
            && handle
                .doc
                .read_commands()
                .is_ok_and(|commands| commands.iter().any(|command| command.id == id));
        let inserted = self.queue_command_reviving(&handle, chat_id, &entry, is_message && !already_queued)?;
        if !inserted {
            return Ok((id, false)); // an entry with this id already exists
        }
        // §7 durable delivery: when another device hosts this chat, nudge its device
        // room so a cold host opens the doc and drains the queue. Fire-and-forget —
        // the command is durable in the doc either way (a host that opens the chat
        // for any other reason still executes it).
        self.nudge_remote_host(chat_id);
        self.spawn_command_delivery(chat_id, entry, transfers);
        Ok((id, true))
    }

    /// Capture at ingestion (contract 5.3, "a queued command captures the
    /// revision"): a user-authored plain `Run` for a Chat with a selected
    /// revision becomes `runWithInstructions` pinned to that selection before
    /// it is written, so a revision applied after an earlier Turn reaches the
    /// next Turn instead of the session's previous one. Clients keep sending
    /// plain `Run`; engine-built follow-ups never pass through here and keep
    /// the session / sidecar pin.
    fn capture_selected_revision(
        &self,
        chat_id: &str,
        payload: SessionCommandPayload,
    ) -> Result<SessionCommandPayload, EngineError> {
        Ok(match payload {
            SessionCommandPayload::Run { request, message_id } => {
                let upgraded = match self.sessions() {
                    Some(sessions) => self.upgrade_manager_role(
                        &sessions, chat_id, &message_id, self.harness_for_request(chat_id, &request),
                    )?,
                    None => None,
                };
                let refreshed = if upgraded.is_none() {
                    self.refresh_directive_revision(chat_id, &message_id).unwrap_or_else(|error| {
                        tracing::warn!(chat = %chat_id, %error, "directive update not delivered");
                        None
                    })
                } else {
                    None
                };
                match upgraded.or(refreshed).or_else(|| self.selected_instruction_revision(chat_id)) {
                    Some(instructions) => SessionCommandPayload::RunWithInstructions {
                        request, message_id, instructions, context_reset_confirmed: false,
                    },
                    None => SessionCommandPayload::Run { request, message_id },
                }
            }
            SessionCommandPayload::AutoMessage { request, message_id, instructions: None } =>
                SessionCommandPayload::AutoMessage { request, message_id,
                    instructions: self.selected_instruction_revision(chat_id) },
            other => other,
        })
    }

    /// An older remote host can dispatch a Manager without its restrictions,
    /// even when the message has no instruction pin.
    fn preflight_manager_host(&self, chat_id: &str) -> Result<(), EngineError> {
        let Some(workspace) = self.workspace() else { return Ok(()); };
        if !workspace.chat_is_manager(chat_id) { return Ok(()); }
        let Some(host_id) = self.remote_host_for(chat_id) else { return Ok(()); };
        let devices = workspace.read_devices()?;
        let host = devices.iter().find(|device| device.id == host_id);
        if !host.is_some_and(|device| device.supports(mast_proto::capabilities::MANAGER_ROLE_V1)) {
            return Err(EngineError::Other(format!(
                "Update Mast on the device hosting this Manager ({host_id}) before sending. Nothing was sent"
            )));
        }
        Ok(())
    }

    /// Ingestion preflight for instruction-bearing commands (contract 5.5),
    /// before anything is written: a remote host must advertise
    /// `work-outline-instruction-envelope-v1/<harness>` (an older or offline
    /// host would otherwise skip the command or run without instructions),
    /// and a local host must be able to deliver right now. Refuses with a
    /// typed `instructionHostUnsupported` outcome and an actionable message.
    fn preflight_instruction_command(
        &self,
        chat_id: &str,
        payload: &SessionCommandPayload,
    ) -> Result<(), EngineError> {
        let harness = match payload {
            SessionCommandPayload::RunWithInstructions { request, .. } => self.harness_for_request(chat_id, request),
            SessionCommandPayload::AutoMessage { request, instructions: Some(_), .. } => self.harness_for_request(chat_id, request),
            _ => return Ok(()),
        };
        self.preflight_instruction_host(chat_id, harness)
    }

    /// [`Self::preflight_instruction_command`] for one harness.
    fn preflight_instruction_host(
        &self,
        chat_id: &str,
        harness: HarnessId,
    ) -> Result<(), EngineError> {
        match self.remote_host_for(chat_id) {
            Some(host_id) => {
                let devices = self
                    .workspace()
                    .map(|ws| ws.read_devices())
                    .transpose()?
                    .unwrap_or_default();
                let host = devices.iter().find(|d| d.id == host_id);
                instruction_delivery::remote_host_preflight(host, &host_id, harness)
                    .map_err(|rejection| EngineError::InstructionDelivery(Box::new(rejection)))
            }
            None => {
                let Some(sessions) = self.sessions() else {
                    return Ok(()); // the drain re-checks once wired
                };
                match sessions.instruction_support(harness)? {
                    mast_harness::InstructionSupport::Supported { .. } => Ok(()),
                    mast_harness::InstructionSupport::Unsupported {
                        reason,
                        upgrade_hint,
                    } => Err(EngineError::InstructionDelivery(Box::new(
                        instruction_delivery::local_harness_unsupported(
                            &self.inner.config.device_id,
                            harness,
                            &reason,
                            upgrade_hint.as_deref(),
                        ),
                    ))),
                }
            }
        }
    }

    /// Write `entry` into the chat's command list. With `revive`, an archived
    /// chat is revived first: the chat task drains the command the moment it
    /// lands, and work item assignment refuses an archived chat, so reviving
    /// afterwards could run the chat without a work item. When the write then
    /// fails, a chat this call revived goes back to archived, so a send that
    /// never happened leaves no trace. `Ok(false)`: an entry with this id
    /// already exists.
    fn queue_command_reviving(
        &self,
        handle: &ChatDocHandle,
        chat_id: &str,
        entry: &SessionCommandEntry,
        revive: bool,
    ) -> Result<bool, EngineError> {
        let revived = revive && self.unarchive_on_send(chat_id);
        let inserted = {
            let _ingress = lock(&handle.work_ingress);
            if self.test_hook("command_insert_failure", chat_id) {
                Err(EngineError::Other("injected command insert failure".into()))
            } else {
                handle.doc.queue_command(entry).map_err(EngineError::from)
            }
        };
        if inserted.is_err() && revived {
            self.rearchive_after_failed_send(handle, chat_id);
        }
        inserted
    }

    /// Undo a revive whose send did not land. Left alone when anything else is
    /// queued for the chat (a pending command or a queue row): that send keeps
    /// the chat in use. The check and the archive happen under the work
    /// ingress (taken after the archive transition lock, like every archive
    /// path), so a command admitted meanwhile is seen. A queue row taken for
    /// delivery (an open delivery claim) and a pending auto message count as
    /// use too. A sender that found the chat already revived and has not yet
    /// inserted can still land in the re-archived chat; that window is one doc
    /// write wide.
    fn rearchive_after_failed_send(&self, handle: &ChatDocHandle, chat_id: &str) {
        let Some(workspace) = self.workspace() else {
            return;
        };
        let in_use = || {
            Self::session_doc_has_queued_turn(&handle.doc).unwrap_or(true)
                || handle.doc.delivery_claims().map_or(true, |claims| !claims.is_empty())
                || handle.doc.read_commands().map_or(true, |commands| {
                    commands.iter().any(|command| {
                        command.status == SessionCommandStatus::Pending
                            && matches!(command.payload, SessionCommandPayload::AutoMessage { .. })
                    })
                })
        };
        if let Err(err) = workspace.archive_chat_unless(chat_id, &handle.work_ingress, in_use) {
            tracing::warn!(chat = %chat_id, error = %err, "re-archive after a failed send failed");
        }
    }

    /// Test seam: the lifecycle hooks of the manager status tracker, which is
    /// where integration tests install them. `false` without a hook.
    fn test_hook(&self, event: &str, chat_id: &str) -> bool {
        self.sessions()
            .is_some_and(|sessions| sessions.agent_tokens().manager_status().test_hook(event, chat_id))
    }

    /// A send revives an archived chat on every device (best-effort). `true`
    /// when this call flipped the chat from archived to active.
    fn unarchive_on_send(&self, chat_id: &str) -> bool {
        let Some(workspace) = self.workspace() else {
            return false;
        };
        self.test_hook("before_revive", chat_id);
        match workspace.chat(chat_id) {
            // A chat a hand-off ended stays archived: its sends go to the successor.
            Ok(Some(chat)) if chat.archived && workspace.superseded_by(chat_id).is_none() => match workspace.set_chat_archived(chat_id, false) {
                Ok(_) => true,
                Err(err) => {
                    tracing::warn!(chat = %chat_id, error = %err, "unarchive on send failed");
                    false
                }
            },
            _ => false,
        }
    }

    fn restore_final_archived_worker(&self, chat_id: &str) {
        if let Some(workspace) = self.workspace()
            && workspace.superseded_by(chat_id).is_none()
            && let Err(error) = workspace.restore_final_archived_chat(chat_id)
        {
            tracing::warn!(%error, chat = %chat_id, "could not restore worker with new work");
        }
    }

    /// Hold a message for later: append it to the doc's queue. Any device may
    /// write here (unlike `messages`), and the change subscription kicks
    /// [`Self::drain_queue`], so a queue that lands while the agent is already
    /// idle goes straight out instead of waiting for a turn that never comes.
    pub fn queue_message(
        &self,
        chat_id: &str,
        text: &str,
        attachments: Vec<String>,
    ) -> Result<String, EngineError> {
        self.queue_message_with_behavior(chat_id, text, attachments, false)
    }

    /// Queue the user's own words, relayed by an agent that was asked to pass
    /// them on (an answer to a Required Action). Authored by the user, so no
    /// quota cap holds it.
    pub fn queue_user_authored_message(
        &self,
        chat_id: &str,
        text: &str,
        attachments: Vec<String>,
    ) -> Result<String, EngineError> {
        self.queue_message_inner(chat_id, text, attachments, false, true, None, None, mast_proto::TurnOrigin::User)
    }

    /// Append a message while preserving the submitter's active-turn policy
    /// on the synchronized row. This matters when another device hosts the
    /// chat: the host, not the submitting UI, decides when to drain it.
    pub fn queue_message_with_behavior(
        &self,
        chat_id: &str,
        text: &str,
        attachments: Vec<String>,
        hold_for_turn_end: bool,
    ) -> Result<String, EngineError> {
        self.queue_message_inner(chat_id, text, attachments, hold_for_turn_end, true, None, None, mast_proto::TurnOrigin::Agent)
    }

    /// Preserve a submitting client's identity across a lost acknowledgement.
    pub async fn queue_message_with_id(
        &self, chat_id: &str, id: &str, text: &str, attachments: Vec<String>,
        hold_for_turn_end: bool,
    ) -> Result<String, EngineError> {
        if id.is_empty() || id.len() > 64 {
            return Err(EngineError::Other("invalid message id".into()));
        }
        let handle = self.open(chat_id)?;
        let _drain = handle.drain_lock.lock().await;
        if handle.doc.read_queue()?.iter().any(|item| item.id == id)
            || handle.doc.read_entries()?.iter().any(|entry| entry.id == id)
        {
            return Ok(id.to_owned());
        }
        self.queue_message_inner(chat_id, text, attachments, hold_for_turn_end, true, Some(id), None, mast_proto::TurnOrigin::Agent)
    }

    /// Serialize a composer submission with source-queue draining and Manager
    /// rotation. A send waiting on a completed handoff follows its successor.
    pub async fn queue_user_message(
        &self, chat_id: &str, id: Option<&str>, text: &str,
        attachments: Vec<String>, hold_for_turn_end: bool, source_chat_id: Option<String>,
    ) -> Result<String, EngineError> {
        self.queue_message_from(chat_id, id, text, attachments, hold_for_turn_end, source_chat_id, mast_proto::TurnOrigin::Agent).await
    }

    /// [`Self::queue_user_message`] with the turn's origin stated by the
    /// caller. Only the composer says `User`; a sender chat always makes the
    /// row agent-led whatever the caller claims.
    #[allow(clippy::too_many_arguments)]
    pub async fn queue_message_from(
        &self, chat_id: &str, id: Option<&str>, text: &str,
        attachments: Vec<String>, hold_for_turn_end: bool, source_chat_id: Option<String>,
        origin: mast_proto::TurnOrigin,
    ) -> Result<String, EngineError> {
        let handle = self.open(chat_id)?;
        let _drain = handle.drain_lock.lock().await;
        let chain = self.committed_handoff_chain(chat_id)?;
        let target = chain.last().expect("chain has source");
        let target_handle = self.open(target)?;
        let _target = if target != chat_id { Some(target_handle.drain_lock.lock().await) } else { None };
        if self.committed_handoff_chain(chat_id)? != chain { return Err(EngineError::Other("Manager handoff changed during send; retry".into())); }
        if let Some(id) = id {
            if id.is_empty() || id.len() > 64 { return Err(EngineError::Other("invalid message id".into())); }
            for chat in &chain {
                let doc = self.open(chat)?;
                // A send the host rejected delivered nothing: answering "already
                // sent" would lose the message, so say so and keep it retryable.
                if doc.doc.read_commands()?.iter().rev().find(|entry| command_payload_message_id(&entry.payload) == Some(id))
                    .is_some_and(|entry| !matches!(entry.status, SessionCommandStatus::Pending | SessionCommandStatus::Applied))
                    && !doc.doc.read_queue()?.iter().any(|item| item.id == id)
                    && !doc.doc.read_entries()?.iter().any(|entry| entry.id == id)
                { return Err(EngineError::Other(mast_proto::REJECTED_MESSAGE_ID_ERROR.into())); }
                if doc.doc.read_queue()?.iter().any(|item| item.id == id)
                    || doc.doc.read_entries()?.iter().any(|entry| entry.id == id)
                    || doc.doc.read_commands()?.iter().any(|entry| command_payload_message_id(&entry.payload) == Some(id))
                { return Ok(id.to_owned()); }
            }
        }
        self.queue_message_inner(target, text, attachments, hold_for_turn_end, true, id, source_chat_id, origin)
    }

    /// Queue an instruction-only note from agent chat `source_chat_id`. It
    /// starts no turn, interrupts nothing and wakes nobody: the row waits,
    /// gated, for the next delivery that starts or steers a turn here (see
    /// `take_release_rows`). A retry with the same id finds the row, or the
    /// transcript entry of a released one, and holds one copy. Follows a
    /// committed hand-off to the successor. Refused when the chat is archived
    /// or the held budget is full; the budget is read under the recipient's
    /// drain lock, at send time only.
    pub async fn hold_message(
        &self, chat_id: &str, id: &str, text: &str, source_chat_id: &str,
    ) -> Result<String, EngineError> {
        if id.is_empty() || id.len() > 64 {
            return Err(EngineError::Other("invalid message id".into()));
        }
        let handle = self.open(chat_id)?;
        let _drain = handle.drain_lock.lock().await;
        let chain = self.committed_handoff_chain(chat_id)?;
        let target = chain.last().expect("chain has source");
        let target_handle = self.open(target)?;
        let _target = if target != chat_id { Some(target_handle.drain_lock.lock().await) } else { None };
        for chat in &chain {
            let doc = self.open(chat)?;
            if doc.doc.read_queue()?.iter().any(|item| item.id == id)
                || doc.doc.delivery_claims()?.iter().any(|claim| claim.item.id == id)
                || doc.doc.read_entries()?.iter().any(|entry| entry.id == id)
            {
                return Ok(id.to_owned());
            }
        }
        if self.workspace().and_then(|workspace| workspace.chat(target).ok().flatten()).is_some_and(|chat| chat.archived) {
            return Err(EngineError::Other(format!("chat {target} is archived; a held note is not accepted")));
        }
        self.refuse_unstarted_role_chat(target)?;
        let (rows, bytes) = target_handle.doc.held_totals()?;
        if rows >= mast_doc::HELD_MAX_ROWS || bytes + text.len() > mast_doc::HELD_MAX_BYTES {
            return Err(EngineError::Other(format!(
                "held budget full for {target} ({rows} rows, {bytes} bytes). Send this as actionable work (auto, run or steer), which delivers every held row first."
            )));
        }
        let now = now_ms();
        {
            let _ingress = lock(&target_handle.work_ingress);
            target_handle.doc.push_queued(&QueuedMessage {
                origin: Default::default(),
                id: id.to_owned(),
                text: text.to_owned(),
                attachments: Vec::new(),
                hold_for_turn_end: false,
                issued_by: self.inner.config.device_id.clone(),
                issued_at: now,
                edited_at: None,
                delivery_gate: Some(QueueDeliveryGate::HeldUntilWork { since_ms: now }),
                source_chat_id: Some(source_chat_id.to_owned()),
            })?;
        }
        target_handle.publish_queue();
        self.save_snapshot(&target_handle);
        Ok(id.to_owned())
    }

    /// Queue an orchestrator wake message. It is not a user message: it never
    /// pulls back or interrupts another wake, and its id is registered with
    /// [`crate::orchestrator_wakes::EventTurns`] by the caller.
    pub(crate) fn queue_event_message(
        &self,
        chat_id: &str,
        text: &str,
        message_id: &str,
    ) -> Result<String, EngineError> {
        self.queue_message_inner(chat_id, text, Vec::new(), false, false, Some(message_id), None, mast_proto::TurnOrigin::Agent)
    }

    /// Thin build-queue wake entry point (W3-T1): a batched `build_jobs` completion message,
    /// queued like an event message (not from the user) with a stable id so a redelivery after an
    /// engine restart is deduplicated.
    pub(crate) fn queue_build_job_wake(&self, chat_id: &str, text: &str, message_id: &str) -> Result<String, EngineError> {
        // The queue itself appends whatever it is given, so the stable id is checked here: a wake
        // that is still queued is the same wake. A successor chat has its own queue; what keeps a
        // hand-off from sending it a wake already delivered is the waiter's `wake_state`.
        if self.open(chat_id)?.doc.has_queued_id(message_id) {
            return Ok(message_id.to_owned());
        }
        self.queue_event_message(chat_id, text, message_id)
    }

    /// Queue context for `chat_id`'s next turn without interrupting or
    /// pulling back anything already queued or running. Drains at once
    /// when the chat is idle.
    pub(crate) fn queue_context_message(
        &self,
        chat_id: &str,
        id: &str,
        text: &str,
    ) -> Result<String, EngineError> {
        if self.sessions().is_some_and(|sessions| sessions.agent_tokens().manager_status().test_hook("queue", chat_id)) {
            return Err(EngineError::Other("injected context queue failure".into()));
        }
        self.queue_message_inner(chat_id, text, Vec::new(), true, false, Some(id), None, mast_proto::TurnOrigin::Agent)
    }

    #[allow(clippy::too_many_arguments)]
    fn queue_message_inner(
        &self,
        chat_id: &str,
        text: &str,
        attachments: Vec<String>,
        hold_for_turn_end: bool,
        from_user: bool,
        message_id: Option<&str>,
        source_chat_id: Option<String>,
        origin: mast_proto::TurnOrigin,
    ) -> Result<String, EngineError> {
        self.queue_message_core(chat_id, text, attachments, hold_for_turn_end, from_user, message_id, source_chat_id, origin, true)
    }

    /// [`Self::queue_message_inner`]. `refresh_directives` brings the chat's
    /// selected instruction revision up to date with the directive ledger
    /// first (IS-T2); the directive update message itself is queued without
    /// it, so it cannot ask for itself again.
    #[allow(clippy::too_many_arguments)]
    // EngineError is large because of its instruction-delivery variant, as for the rest of this file.
    #[allow(clippy::result_large_err)]
    fn queue_message_core(
        &self,
        chat_id: &str,
        text: &str,
        attachments: Vec<String>,
        hold_for_turn_end: bool,
        from_user: bool,
        message_id: Option<&str>,
        source_chat_id: Option<String>,
        origin: mast_proto::TurnOrigin,
        refresh_directives: bool,
    ) -> Result<String, EngineError> {
        self.preflight_manager_host(chat_id)?;
        if from_user {
            self.refuse_unstarted_role_chat(chat_id)?;
        }
        let handle = self.open(chat_id)?;
        let id = message_id.map(str::to_owned).unwrap_or_else(new_id);
        // Capture at queue time (acceptance 10): the row is delivered with the
        // revision the Chat had selected when the user queued it, even if a
        // newer one is applied before it drains.
        // A new user send to a Manager that predates its role gains the role
        // here too; rows already queued keep the pin they were queued with.
        let upgraded = if from_user {
            match self.sessions() {
                Some(sessions) => self.upgrade_manager_role(&sessions, chat_id, &id, self.harness_for(chat_id))?,
                None => None,
            }
        } else {
            None
        };
        // A changed directive list reaches the chat with its next message. A
        // failure leaves the send as it was: the next message tries again.
        let refreshed = if refresh_directives && upgraded.is_none() {
            self.refresh_directive_revision(chat_id, &id).unwrap_or_else(|error| {
                tracing::warn!(chat = %chat_id, %error, "directive update not delivered");
                None
            })
        } else {
            None
        };
        let instructions = upgraded.or(refreshed).or_else(|| self.selected_instruction_revision(chat_id));
        // A pinned row needs a host that can deliver it (an older host would
        // ignore the pin and run the row without instructions).
        if instructions.is_some() {
            self.preflight_instruction_host(chat_id, self.harness_for(chat_id))?;
        }
        if from_user {
            // Only interrupt event work after all send preflights succeed.
            self.pull_pending_event_message(chat_id);
            self.spawn_interrupt_event_turn(chat_id);
        }
        let person_typed = from_user && source_chat_id.is_none();
        {
            let _ingress = lock(&handle.work_ingress);
            handle.doc.push_queued_marked(
                &QueuedMessage {
                    id: id.clone(),
                    text: text.to_string(),
                    attachments,
                    hold_for_turn_end,
                    issued_by: self.inner.config.device_id.clone(),
                    issued_at: now_ms(),
                    edited_at: None,
                    delivery_gate: None,
                    origin: if source_chat_id.is_some() { mast_proto::TurnOrigin::Agent } else { origin },
                    source_chat_id,
                },
                instructions.as_ref(),
                person_typed,
            )?;
        }
        handle.publish_queue();
        // Only a user message revives a chat; system wake messages must not.
        if from_user {
            self.unarchive_on_send(chat_id);
        }
        self.nudge_remote_host(chat_id);
        Ok(id)
    }

    /// Retype a queued message. Empty text deletes the row — emptying the box
    /// is how you say "drop it". `false` when the row is already gone.
    pub async fn update_queued_message(
        &self,
        chat_id: &str,
        id: &str,
        text: &str,
    ) -> Result<bool, EngineError> {
        if text.trim().is_empty() && self.inner.event_turns.is_final_handback_message(chat_id, id) {
            let handle = self.open(chat_id)?;
            let _drain = handle.drain_lock.try_lock()
                .map_err(|_| EngineError::Other("queue is busy; retry removal".into()))?;
            return self.remove_queued_row(&handle, id);
        }
        let handle = self.open(chat_id)?;
        if let Some(sessions) = self.sessions() {
            sessions.agent_tokens().manager_status().test_hook("before_queue_text_edit_drain", chat_id);
        }
        let _drain = handle.drain_lock.lock().await;
        self.update_queued_message_locked(&handle, id, text)
    }

    /// Check recovery provenance with the host drain lock already held. A
    /// completed recovery cannot appear between classification and mutation.
    pub(crate) fn update_queued_message_locked(
        &self, handle: &ChatDocHandle, id: &str, text: &str,
    ) -> Result<bool, EngineError> {
        let chat_id = &handle.chat_id;
        let (changed, durable) = self.with_queue_row_available(chat_id, id, || {
            let durable = handle.doc.is_recovered_steer(id) || handle.doc.was_discarded_steer(id);
            Ok((handle.doc.set_queued_text(id, text, now_ms())?, durable))
        })?;
        if durable {
            self.persist_recovered_steer_disposition(handle)?;
        }
        let discarded = text.trim().is_empty() && handle.doc.was_discarded_steer(id);
        if changed || discarded {
            handle.publish_queue();
            if text.trim().is_empty() {
                self.forget_side_absorb_row(chat_id, id);
                self.discard_quota_hold(id);
            }
        }
        Ok(changed || discarded)
    }

    /// Exercise a queue edit while a test already holds the drain lock.
    #[cfg(debug_assertions)]
    #[doc(hidden)]
    pub fn test_update_queued_message_locked(
        &self, handle: &ChatDocHandle, _guard: &tokio::sync::MutexGuard<'_, ()>, id: &str, text: &str,
    ) -> Result<bool, EngineError> {
        self.update_queued_message_locked(handle, id, text)
    }

    /// Reorder a queued message (drag, or the up/down buttons).
    pub fn move_queued_message(
        &self,
        chat_id: &str,
        id: &str,
        to_index: usize,
    ) -> Result<bool, EngineError> {
        let handle = self.open(chat_id)?;
        let changed = self.with_queue_row_available(chat_id, id, || {
            Ok(handle.doc.move_queued(id, to_index)?)
        })?;
        if changed {
            handle.publish_queue();
        }
        Ok(changed)
    }

    /// Cancel one queued message at the chat host. Removal shares the same
    /// lock as automatic and explicit delivery, so the acknowledgement is the
    /// linearization point: `true` guarantees this host did not take the row.
    pub async fn remove_queued_message(
        &self,
        chat_id: &str,
        id: &str,
    ) -> Result<bool, EngineError> {
        if !self.is_host(chat_id) {
            return Err(EngineError::Other(format!(
                "device {} does not host chat {chat_id}",
                self.inner.config.device_id
            )));
        }
        let handle = self.open(chat_id)?;
        let _drain = handle.drain_lock.lock().await;
        self.remove_queued_row(&handle, id)
    }

    /// Call with the drain held, so a confirmed deletion cannot race delivery.
    fn remove_queued_row(&self, handle: &ChatDocHandle, id: &str) -> Result<bool, EngineError> {
        let turns = &self.inner.event_turns;
        let chat_id = handle.chat_id();
        self.with_queue_row_available(chat_id, id, || Ok(()))?;
        if !handle.doc.read_queue()?.iter().any(|item| item.id == id)
            && !handle.doc.was_discarded_steer(id)
        {
            return Ok(false);
        }
        let handback = turns.cancel_removed_handback(chat_id, id).map_err(EngineError::Other)?;
        let removed = handle.doc.remove_queued(id)?;
        let discarded = handle.doc.was_discarded_steer(id);
        if discarded {
            self.persist_recovered_steer_disposition(handle)?;
        }
        if removed || discarded {
            self.discard_quota_hold(id);
            handle.publish_queue();
            self.forget_side_absorb_row(chat_id, id);
            if handback {
                turns.finish_removed_handback(handle, id);
            }
        }
        Ok(removed || discarded)
    }

    /// Acquire the host-side right to edit one queued row. This operation and
    /// every queue take share `drain_lock`, making the ACK the linearization
    /// point: after Acquired the row cannot race into the agent.
    pub async fn begin_queued_message_edit(
        &self,
        chat_id: &str,
        id: &str,
        owner_device_id: &str,
        owner_instance_id: &str,
    ) -> Result<BeginQueueEditOutcome, EngineError> {
        if !self.is_host(chat_id) {
            return Err(EngineError::Other(format!(
                "device {} does not host chat {chat_id}",
                self.inner.config.device_id
            )));
        }
        let handle = self.open(chat_id)?;
        let _drain = handle.drain_lock.lock().await;
        self.with_queue_row_available(chat_id, id, || Ok(()))?;
        let now = now_ms();
        let Some(item) = handle
            .doc
            .read_queue()?
            .into_iter()
            .find(|item| item.id == id)
        else {
            return Ok(BeginQueueEditOutcome::Missing);
        };
        // A held note is removed or released, never edited in place: an edit
        // would replace the gate and turn it into an ordinary note.
        if is_held_row(&item) {
            return Ok(BeginQueueEditOutcome::Missing);
        }
        if let Some(QueueDeliveryGate::Editing {
            owner_device_id,
            expires_at_ms,
            ..
        }) = &item.delivery_gate
            && *expires_at_ms > now
        {
            return Ok(BeginQueueEditOutcome::Locked {
                owner_device_id: owner_device_id.clone(),
                expires_at_ms: *expires_at_ms,
            });
        }

        let lease_id = match &item.delivery_gate {
            Some(QueueDeliveryGate::ReviewRequired { previous_lease_id, .. })
            | Some(QueueDeliveryGate::Editing { lease_id: previous_lease_id, .. })
                if is_steer_recovery_lease(previous_lease_id) =>
            {
                steer_recovery_lease(&new_id())
            }
            _ => new_id(),
        };
        let expires_at_ms = now + QUEUE_EDIT_LEASE_MS;
        let gate = QueueDeliveryGate::Editing {
            lease_id: lease_id.clone(),
            owner_device_id: owner_device_id.to_string(),
            owner_instance_id: owner_instance_id.to_string(),
            acquired_at_ms: now,
            expires_at_ms,
            base_text_hash: queue_text_hash(&item.text),
        };
        let base_text_hash = queue_text_hash(&item.text);
        if !handle.doc.set_queued_delivery_gate(id, Some(&gate))? {
            return Ok(BeginQueueEditOutcome::Missing);
        }
        handle.publish_queue();
        // A crash immediately after the client sees Acquired must not reopen
        // the row as sendable from a pre-lease snapshot.
        self.save_snapshot(&handle);
        self.arm_queue_edit_expiry(&handle, id, &lease_id, expires_at_ms);
        Ok(BeginQueueEditOutcome::Acquired {
            lease_id,
            text: item.text,
            attachments: item.attachments,
            base_text_hash,
            expires_at_ms,
        })
    }

    /// Extend an edit lease. An already-expired generation is never revived;
    /// it remains blocked and will be surfaced as ReviewRequired.
    pub async fn renew_queued_message_edit(
        &self,
        chat_id: &str,
        id: &str,
        lease_id: &str,
    ) -> Result<RenewQueueEditOutcome, EngineError> {
        if !self.is_host(chat_id) {
            return Err(EngineError::Other(format!(
                "device {} does not host chat {chat_id}",
                self.inner.config.device_id
            )));
        }
        let handle = self.open(chat_id)?;
        let _drain = handle.drain_lock.lock().await;
        self.with_queue_row_available(chat_id, id, || Ok(()))?;
        let now = now_ms();
        let Some(item) = handle
            .doc
            .read_queue()?
            .into_iter()
            .find(|item| item.id == id)
        else {
            return Ok(RenewQueueEditOutcome::Missing);
        };
        let Some(QueueDeliveryGate::Editing {
            lease_id: current,
            owner_device_id,
            owner_instance_id,
            acquired_at_ms,
            expires_at_ms,
            base_text_hash,
        }) = &item.delivery_gate
        else {
            return Ok(RenewQueueEditOutcome::Lost);
        };
        if current != lease_id || *expires_at_ms <= now {
            if current == lease_id && *expires_at_ms <= now {
                let review = self.review_after_queue_edit_expires(&item, current, owner_device_id, base_text_hash);
                let _ = handle.doc.set_queued_delivery_gate(id, Some(&review));
                handle.publish_queue();
                self.save_snapshot(&handle);
            }
            return Ok(RenewQueueEditOutcome::Lost);
        }
        let expires_at_ms = now + QUEUE_EDIT_LEASE_MS;
        let renewed = QueueDeliveryGate::Editing {
            lease_id: current.clone(),
            owner_device_id: owner_device_id.clone(),
            owner_instance_id: owner_instance_id.clone(),
            acquired_at_ms: *acquired_at_ms,
            expires_at_ms,
            base_text_hash: base_text_hash.clone(),
        };
        if !handle.doc.set_queued_delivery_gate(id, Some(&renewed))? {
            return Ok(RenewQueueEditOutcome::Missing);
        }
        handle.publish_queue();
        self.arm_queue_edit_expiry(&handle, id, lease_id, expires_at_ms);
        Ok(RenewQueueEditOutcome::Renewed { expires_at_ms })
    }

    /// Resolve an edit lease. A late finish may still resolve the matching
    /// ReviewRequired generation, but can never affect a newer lease.
    pub async fn finish_queued_message_edit(
        &self,
        chat_id: &str,
        id: &str,
        lease_id: &str,
        action: FinishQueueEditAction,
        text: Option<&str>,
        expected_text_hash: Option<&str>,
    ) -> Result<FinishQueueEditOutcome, EngineError> {
        self.finish_queued_message_edit_with_attachments(
            chat_id,
            id,
            lease_id,
            action,
            text,
            expected_text_hash,
            None,
        )
        .await
    }

    #[allow(clippy::too_many_arguments)] // flat parameters; a params struct would reshape every caller
    pub async fn finish_queued_message_edit_with_attachments(
        &self,
        chat_id: &str,
        id: &str,
        lease_id: &str,
        action: FinishQueueEditAction,
        text: Option<&str>,
        expected_text_hash: Option<&str>,
        attachments: Option<&[String]>,
    ) -> Result<FinishQueueEditOutcome, EngineError> {
        if !self.is_host(chat_id) {
            return Err(EngineError::Other(format!(
                "device {} does not host chat {chat_id}",
                self.inner.config.device_id
            )));
        }
        if action == FinishQueueEditAction::Commit
            && (text.is_none() || expected_text_hash.is_none())
        {
            return Err(EngineError::Other(
                "commit requires text and expectedTextHash".into(),
            ));
        }
        let handle = self.open(chat_id)?;
        let request = serde_json::to_string(&(lease_id, action, text, expected_text_hash, attachments))
            .map_err(|error| EngineError::Other(error.to_string()))?;
        let receipt = queue_text_hash(&request);
        let outcome_for_action = match action {
            FinishQueueEditAction::Commit => FinishQueueEditOutcome::Committed,
            FinishQueueEditAction::Cancel => FinishQueueEditOutcome::Cancelled,
            FinishQueueEditAction::Discard => FinishQueueEditOutcome::Discarded,
            FinishQueueEditAction::ReleaseUnchanged => FinishQueueEditOutcome::Released,
        };
        let outcome = {
            let drain = handle.drain_lock.lock().await;
            self.with_queue_row_available(chat_id, id, || Ok(()))?;
            if handle.doc.recovered_steer_edit_matches(id, &receipt) {
                self.persist_recovered_steer_disposition(&handle)?;
                handle.publish_queue();
                if handle.doc.was_discarded_steer(id) {
                    self.forget_side_absorb_row(chat_id, id);
                    self.discard_quota_hold(id);
                }
                drop(drain);
                self.drain_queue(&handle).await;
                return Ok(outcome_for_action);
            }
            let Some(item) = handle
                .doc
                .read_queue()?
                .into_iter()
                .find(|item| item.id == id)
            else {
                return Ok(FinishQueueEditOutcome::Missing);
            };
            let (current_lease, base_text_hash) = match &item.delivery_gate {
                Some(QueueDeliveryGate::Editing {
                    lease_id,
                    base_text_hash,
                    ..
                }) => (lease_id, base_text_hash),
                Some(QueueDeliveryGate::ReviewRequired {
                    previous_lease_id,
                    base_text_hash,
                    ..
                }) => (previous_lease_id, base_text_hash),
                Some(
                    QueueDeliveryGate::InstructionContextResetRequired { .. }
                    | QueueDeliveryGate::HeldUntilWork { .. },
                )
                | None => {
                    return Ok(FinishQueueEditOutcome::Lost);
                }
            };
            if current_lease != lease_id {
                return Ok(FinishQueueEditOutcome::Lost);
            }
            if is_steer_recovery_lease(current_lease) {
                let Some(QueueDeliveryGate::Editing { expires_at_ms, .. }) = &item.delivery_gate else {
                    return Ok(FinishQueueEditOutcome::Lost);
                };
                let expired = *expires_at_ms <= now_ms();
                // Escape and switching chats both cancel an edit. Applying
                // either to a recovered steer must keep it behind review.
                if expired || action == FinishQueueEditAction::Cancel {
                    let review = self.steer_recovery_gate(&item, steer_recovery_lease(&new_id()));
                    if !handle.doc.set_queued_delivery_gate(id, Some(&review))? {
                        return Ok(FinishQueueEditOutcome::Missing);
                    }
                    handle.publish_queue();
                    self.save_snapshot(&handle);
                    return Ok(if expired { FinishQueueEditOutcome::Lost } else { FinishQueueEditOutcome::Cancelled });
                }
            }
            if action == FinishQueueEditAction::Commit
                && (expected_text_hash != Some(base_text_hash.as_str())
                    || queue_text_hash(&item.text) != *base_text_hash)
            {
                return Ok(FinishQueueEditOutcome::Conflict {
                    current_text: item.text,
                });
            }

            let replacement = match action {
                FinishQueueEditAction::Commit => Some(text.unwrap_or_default()),
                FinishQueueEditAction::Cancel | FinishQueueEditAction::ReleaseUnchanged => None,
                FinishQueueEditAction::Discard => Some(""),
            };
            let durable = handle.doc.is_recovered_steer(id);
            let discarding = replacement.is_some_and(|text| text.trim().is_empty());
            let handback = discarding && self.inner.event_turns.cancel_removed_handback(chat_id, id)
                .map_err(EngineError::Other)?;
            if !handle.doc.finish_queued_edit_recording(
                id,
                replacement,
                if action == FinishQueueEditAction::Commit {
                    attachments
                } else {
                    None
                },
                now_ms(),
                durable.then_some(receipt.as_str()),
            )? {
                return Ok(FinishQueueEditOutcome::Missing);
            }
            if durable {
                self.persist_recovered_steer_disposition(&handle)?;
            } else {
                self.save_snapshot(&handle);
            }
            handle.publish_queue();
            if discarding {
                self.forget_side_absorb_row(chat_id, id);
                self.discard_quota_hold(id);
                if handback {
                    self.inner.event_turns.finish_removed_handback(&handle, id);
                }
            }
            outcome_for_action
        };
        // Turn-end may already have happened while the edit was open.
        self.drain_queue(&handle).await;
        Ok(outcome)
    }

    fn arm_existing_queue_edit_expiries(&self, handle: &Arc<ChatDocHandle>) {
        let Ok(queue) = handle.doc.read_queue() else {
            return;
        };
        for item in queue {
            if let Some(QueueDeliveryGate::Editing {
                lease_id,
                expires_at_ms,
                ..
            }) = item.delivery_gate
            {
                self.arm_queue_edit_expiry(handle, &item.id, &lease_id, expires_at_ms);
            }
        }
    }

    fn arm_queue_edit_expiry(
        &self,
        handle: &Arc<ChatDocHandle>,
        id: &str,
        lease_id: &str,
        expires_at_ms: i64,
    ) {
        let delay_ms = expires_at_ms.saturating_sub(now_ms()).max(0) as u64;
        let host = self.clone();
        let handle = handle.clone();
        let id = id.to_string();
        let lease_id = lease_id.to_string();
        self.spawn_worker(async move {
            tokio::time::sleep(std::time::Duration::from_millis(delay_ms)).await;
            host.expire_queued_message_edit(&handle, &id, &lease_id, expires_at_ms)
                .await;
        });
    }

    /// Expire exactly the lease generation that scheduled this wake. A stale
    /// timer from before a renewal observes a different deadline and no-ops;
    /// timers for other rows are completely independent.
    async fn expire_queued_message_edit(
        &self,
        handle: &Arc<ChatDocHandle>,
        id: &str,
        lease_id: &str,
        scheduled_expires_at_ms: i64,
    ) {
        let changed = {
            let _drain = handle.drain_lock.lock().await;
            let Ok(queue) = handle.doc.read_queue() else {
                return;
            };
            let Some(item) = queue.into_iter().find(|item| item.id == id) else {
                return;
            };
            let Some(QueueDeliveryGate::Editing {
                lease_id: current_lease_id,
                owner_device_id,
                expires_at_ms,
                base_text_hash,
                ..
            }) = &item.delivery_gate
            else {
                return;
            };
            if current_lease_id != lease_id
                || *expires_at_ms != scheduled_expires_at_ms
                || *expires_at_ms > now_ms()
            {
                return;
            }
            let review = self.review_after_queue_edit_expires(
                &item, current_lease_id, owner_device_id, base_text_hash,
            );
            let Ok(changed) = handle.doc.set_queued_delivery_gate(id, Some(&review)) else {
                return;
            };
            if changed {
                handle.publish_queue();
                self.save_snapshot(handle);
            }
            changed
        };
        if changed {
            // If this was the head, the drain now observes ReviewRequired. If
            // it was not, publishing still updates every client's row state.
            self.drain_queue(handle).await;
        }
    }

    pub(crate) fn persist_recovered_steer_disposition(&self, handle: &ChatDocHandle) -> Result<(), EngineError> {
        if self.sessions().is_some_and(|sessions| {
            sessions.agent_tokens().manager_status().test_hook("recovered_steer_disposition_flush", &handle.chat_id)
        }) {
            return Err(EngineError::Other("injected recovered steer disposition flush failure".into()));
        }
        self.persist_open_chat_now(handle)
    }

    /// Retire an obsolete system wake. This is disposal, unlike the take
    /// performed by the live delivery paths.
    pub(crate) fn retire_queued_wake_row(&self, handle: &ChatDocHandle, id: &str) -> Result<bool, EngineError> {
        if handle.doc.is_recovered_steer(id) || handle.doc.was_discarded_steer(id) {
            handle.doc.remove_queued(id)?;
            self.persist_recovered_steer_disposition(handle)?;
            self.discard_quota_hold(id);
            return Ok(handle.doc.was_discarded_steer(id));
        }
        let taken = handle.doc.take_queued(id)?.is_some();
        if taken {
            self.discard_quota_hold(id);
        }
        Ok(taken)
    }

    fn take_queue_row_for_delivery(
        &self, handle: &ChatDocHandle, id: &str,
    ) -> Result<Option<QueuedMessage>, EngineError> {
        if handle.doc.is_recovered_steer(id) {
            self.persist_recovered_steer_disposition(handle)?;
        }
        // Orchestrator wakes and system rows (reminders, worker reports) keep
        // their own ledgers and replay; a second owner here would restore
        // them twice or park a system nudge behind a human review gate. Only
        // what a person queued gets a delivery claim.
        // (The wake check is a guard; wake rows also carry the system prefix.)
        let claimed = !self.inner.event_turns.is_event_message(id)
            && handle
                .doc
                .read_queue()?
                .iter()
                .find(|row| row.id == id)
                .is_some_and(|row| !row.text.starts_with(mast_proto::SYSTEM_MESSAGE_PREFIX));
        Ok(if claimed {
            handle.doc.take_queued_for_delivery_claimed(id, &self.inner.config.device_id, now_ms())?
        } else {
            handle.doc.take_queued_for_delivery(id)?
        })
    }

    /// "Send this one now": take it out of the queue and put it in front of the
    /// agent, interrupting whatever is running. Deliberately blunt — it is the
    /// explicit override. The empty-composer Enter gesture reaches this path
    /// only when the selected provider cannot steer the row. `false` when
    /// another device already took it.
    pub async fn send_queued_now(&self, chat_id: &str, id: &str) -> Result<bool, EngineError> {
        if !self.is_host(chat_id) {
            return Err(EngineError::Other(format!(
                "device {} does not host chat {chat_id}",
                self.inner.config.device_id
            )));
        }
        let handle = self.open(chat_id)?;
        // Sending one now sends ONE: the lock keeps the flush out of the idle
        // window the interrupt opens, and out of the take itself.
        let _drain = handle.drain_lock.lock().await;
        let _delivery = handle.delivery_lock.lock().await;
        self.require_no_queue_recovery(chat_id)?;
        let Some(candidate) = handle
            .doc
            .read_queue()?
            .into_iter()
            .find(|item| item.id == id)
        else {
            return Ok(false);
        };
        if candidate.delivery_gate.is_some() {
            return Err(EngineError::Other(
                "queued message is blocked for editing or review".into(),
            ));
        }
        let sessions = self.sessions().ok_or_else(|| EngineError::Other("sessions engine not wired".into()))?;
        let _dispatch = sessions.reserve_queue_dispatch(chat_id).await.ok_or(EngineError::WorkerSwapInProgress)?;
        let pin = handle.doc.queued_instructions(id);
        let confirmed = handle.doc.queued_context_reset_confirmed(id);
        self.note_dispatching(&handle.chat_id, id);
        let taken = self.take_queue_row_for_delivery(&handle, id);
        let Some(item) = (match taken {
            Ok(Some(item)) => Some(item),
            Ok(None) => None,
            Err(error) => {
                self.note_dispatch_failed(&handle.chat_id, id);
                return Err(error);
            }
        }) else {
            self.note_dispatch_failed(&handle.chat_id, id);
            return Ok(false);
        };
        let was_paused = handle.queue_paused.swap(false, Ordering::AcqRel);
        handle.publish_queue();
        if self.simulated_crash_after_take(chat_id) {
            return Ok(true);
        }
        if let Err(err) = self
            .dispatch_queued(&handle, &item, pin.clone(), confirmed, QueueSend::Interrupt)
            .await
        {
            if was_paused {
                handle.queue_paused.store(true, Ordering::Release);
            }
            // Put it back rather than swallowing what the user typed — at the
            // head, because the user just said this one was the urgent one.
            restore_queued(&handle, 0, &item, pin.as_ref(), confirmed, Some(&err));
            self.settle_restore(&handle, &item.id);
            return Err(err);
        }
        Ok(true)
    }

    /// Promote one held row without ever interrupting a turn. A live,
    /// steerable turn receives it as steering; if that turn has already ended,
    /// it starts normally as the next turn. Unsupported harnesses and
    /// attachment-bearing rows stay untouched.
    pub async fn steer_queued_now(&self, chat_id: &str, id: &str) -> Result<bool, EngineError> {
        if !self.is_host(chat_id) {
            return Err(EngineError::Other(format!(
                "device {} does not host chat {chat_id}",
                self.inner.config.device_id
            )));
        }
        let handle = self.open(chat_id)?;
        let _drain = handle.drain_lock.lock().await;
        let _delivery = handle.delivery_lock.lock().await;
        self.require_no_queue_recovery(chat_id)?;
        let Some(sessions) = self.sessions() else {
            return Err(EngineError::Other("sessions engine not wired".into()));
        };
        if !sessions.steers_mid_turn(self.harness_for(chat_id)) {
            return Err(EngineError::Other(
                "the selected agent cannot accept mid-turn steering".into(),
            ));
        }
        let Some(candidate) = handle
            .doc
            .read_queue()?
            .into_iter()
            .find(|item| item.id == id)
        else {
            return Ok(false);
        };
        if !candidate.attachments.is_empty() {
            return Err(EngineError::Other(
                "messages with attachments cannot be steered mid-turn".into(),
            ));
        }
        if candidate.delivery_gate.is_some() {
            return Err(EngineError::Other(
                "queued message is blocked for editing or review".into(),
            ));
        }
        let pin = handle.doc.queued_instructions(id);
        // A row captured under a different revision than the live Execution
        // Session never steers into its Turn (acceptance 11).
        if let Some(pin) = &pin
            && sessions
                .live_instruction_pin(chat_id)
                .is_some_and(|live| live.as_ref() != Some(pin))
        {
            return Err(EngineError::Other(
                crate::sessions::TURN_BOUNDARY_MESSAGE.into(),
            ));
        }
        let _dispatch = sessions.reserve_queue_dispatch(chat_id).await.ok_or(EngineError::WorkerSwapInProgress)?;
        let confirmed = handle.doc.queued_context_reset_confirmed(id);
        self.note_dispatching(&handle.chat_id, id);
        let taken = self.take_queue_row_for_delivery(&handle, id);
        let Some(item) = (match taken {
            Ok(Some(item)) => Some(item),
            Ok(None) => None,
            Err(error) => {
                self.note_dispatch_failed(&handle.chat_id, id);
                return Err(error);
            }
        }) else {
            self.note_dispatch_failed(&handle.chat_id, id);
            return Ok(false);
        };
        let was_paused = handle.queue_paused.swap(false, Ordering::AcqRel);
        handle.publish_queue();
        if self.simulated_crash_after_take(chat_id) {
            return Ok(true);
        }
        // Always attempt the non-interrupting path first. If no turn exists,
        // `dispatch_queued` falls through to NextTurn; if a new turn appeared
        // after our capability check, the prompt steers that turn instead.
        if let Err(err) = self
            .dispatch_queued(&handle, &item, pin.clone(), confirmed, QueueSend::Steer)
            .await
        {
            if was_paused {
                handle.queue_paused.store(true, Ordering::Release);
            }
            restore_queued(&handle, 0, &item, pin.as_ref(), confirmed, Some(&err));
            self.settle_restore(&handle, &item.id);
            return Err(err);
        }
        Ok(true)
    }

    /// Orchestrator wake bookkeeping shared with the wake service.
    pub fn event_turns(&self) -> Arc<crate::orchestrator_wakes::EventTurns> {
        self.inner.event_turns.clone()
    }

    /// The Manager status reminder, if `id` is it, is being taken for dispatch:
    /// it is in flight, not cancelled, until the dispatch settles.
    fn note_dispatching(&self, chat_id: &str, id: &str) {
        if let Some(sessions) = self.sessions() {
            sessions.agent_tokens().manager_status().mark_dispatching(chat_id, id);
        }
    }

    /// A failed dispatch has put its row back: it is no longer in flight, and
    /// is queued again. If the queue is read and the row is not in it, the
    /// restore failed and the message is lost: the reminder is released so that
    /// the next owing turn asks again, rather than waiting on a row that will
    /// never come. If the queue cannot be read, nothing is known and the
    /// reminder stays reserved. The reminder stays in flight until this has
    /// looked, so the gap between the failure and the restore can never read as
    /// a cancellation.
    fn settle_restore(&self, handle: &ChatDocHandle, id: &str) {
        let Some(sessions) = self.sessions() else {
            return;
        };
        let tracker = sessions.agent_tokens();
        let tracker = tracker.manager_status();
        match handle.doc.read_queue() {
            Ok(queue) if queue.iter().all(|row| row.id != id) => {
                tracker.reminder_lost(&handle.chat_id, id)
            }
            // Back in the queue, or the queue cannot be read: nothing says the
            // row is lost, so the reminder stays reserved and no longer in flight.
            Ok(_) | Err(_) => tracker.dispatch_failed(&handle.chat_id, id),
        }
    }

    /// The dispatch of `id` did not happen and its row is back in the queue (or
    /// was never taken).
    fn note_dispatch_failed(&self, chat_id: &str, id: &str) {
        if let Some(sessions) = self.sessions() {
            sessions.agent_tokens().manager_status().dispatch_failed(chat_id, id);
        }
    }

    /// Take a queued row back out before it is dispatched. `false` when it is no
    /// longer queued (it was dispatched, or taken for dispatch).
    pub(crate) fn withdraw_queued(&self, chat_id: &str, id: &str) -> Result<bool, EngineError> {
        let handle = self.open(chat_id)?;
        let taken = self.with_queue_row_available(chat_id, id, || Ok(handle.doc.take_queued(id)?))?;
        match taken {
            Some(_) => {
                self.discard_quota_hold(id);
                handle.publish_queue();
                Ok(true)
            }
            None => Ok(false),
        }
    }

    /// Remove a wake row regardless of its delivery gate. A disabled final
    /// report must not stay queued behind an edit/review gate, where clearing
    /// the gate would later deliver it.
    pub(crate) fn discard_queued_wake(&self, chat_id: &str, id: &str) -> Result<bool, EngineError> {
        if self.sessions().is_some_and(|sessions| sessions.agent_tokens().manager_status().test_hook("discard_wake", chat_id)) {
            return Err(EngineError::Other("injected wake discard failure".into()));
        }
        let handle = self.open(chat_id)?;
        let removed = handle.doc.remove_queued(id)?;
        if removed {
            self.discard_quota_hold(id);
            handle.publish_queue();
        }
        Ok(removed)
    }

    /// A wake message still waiting in the queue is taken back out and its
    /// events handed back to the wake service.
    pub(crate) fn pull_pending_event_message(&self, chat_id: &str) {
        let turns = &self.inner.event_turns;
        let Some(message_id) = turns.pending_message(chat_id) else {
            return;
        };
        let handle = match self.open(chat_id) {
            Ok(handle) => handle,
            Err(error) => {
                tracing::warn!(chat = %chat_id, %error, "opening queue to pull pending wake failed");
                return;
            }
        };
        if handle.doc.is_recovered_steer(&message_id) {
            return;
        }
        let taken = self.with_queue_row_available(chat_id, &message_id, || {
            Ok(handle.doc.take_queued(&message_id)?)
        });
        match taken {
            Ok(Some(_)) => {
                self.discard_quota_hold(&message_id);
                turns.cancel_pulled_message(&handle, &message_id);
                handle.publish_queue();
            }
            Ok(None) => {
                // The drain already took it: it is a turn now (or about to be).
                turns.mark_dispatched(chat_id);
            }
            Err(error) => tracing::warn!(chat = %chat_id, %error, "pulling pending wake from queue failed"),
        }
    }

    fn spawn_interrupt_event_turn(&self, chat_id: &str) {
        if !self.inner.event_turns.has_started(chat_id) {
            return;
        }
        let host = self.clone();
        let chat_id = chat_id.to_owned();
        self.spawn_worker(async move {
            host.yield_event_turn_to_user(&chat_id).await;
        });
    }

    /// The user's message goes first: pull a wake that has not started, or
    /// interrupt the event-started turn so the message runs next.
    pub async fn yield_event_turn_to_user(&self, chat_id: &str) {
        self.pull_pending_event_message(chat_id);
        let turns = &self.inner.event_turns;
        if !turns.has_started(chat_id) {
            return;
        }
        turns.clear(chat_id);
        if let Some(sessions) = self.sessions() {
            // Dispatched but the turn may not be in flight yet: give it a
            // moment, so the message never queues behind an event turn.
            for _ in 0..150 {
                if sessions.turn_in_flight(chat_id) {
                    break;
                }
                tokio::time::sleep(std::time::Duration::from_millis(20)).await;
            }
            if !sessions.turn_in_flight(chat_id) {
                return;
            }
            tracing::info!(chat = %chat_id, "interrupting an event-started turn for a user message");
            let _ = sessions.interrupt(chat_id).await;
        }
    }

    /// Host-only: hand queued messages to the agent when there is somewhere to
    /// put them.
    ///
    /// - Idle: send the head as the next turn (and loop — the agent is free).
    /// - Turn in flight: hold. The turn-end watcher comes back for it.
    ///
    /// One at a time by design: each send changes the status this reads.
    pub async fn drain_queue(&self, handle: &Arc<ChatDocHandle>) {
        self.drain_queue_with(handle, false).await;
    }

    /// `retry_held` is set only by the quota waker: a head row with an open
    /// quota hold stays queued, untouched, until the provider reports
    /// headroom. Any other drain trigger that took it would flash it out of
    /// the queue and back, over and over, while the cap holds.
    async fn drain_queue_with(&self, handle: &Arc<ChatDocHandle>, retry_held: bool) {
        let Some(sessions) = self.sessions() else {
            return; // executor not wired yet; the set_sessions kick re-drains
        };
        if !self.is_host(&handle.chat_id) {
            return;
        }
        // A queued row must not start a turn ahead of a hand-off successor's
        // first one: the rows drain after it, as usual.
        if self.first_turn_held(&handle.chat_id) {
            return;
        }
        // One drain at a time per chat. Waiters are cheap: whoever takes the
        // lock next re-reads the queue and the status, so a drain that became
        // unnecessary while it waited simply finds nothing to do.
        let _drain = handle.drain_lock.lock().await;
        // An archived side chat stops for good. Archiving interrupts its turn
        // at once, and that turn's end kicks this drain before the reaper
        // (`retire_side_chat`) takes the lock to drop the queue: read under
        // the lock, so no row starts a turn in between.
        if self.workspace().and_then(|workspace| workspace.chat(&handle.chat_id).ok().flatten())
            .is_some_and(|chat| chat.is_side_chat() && chat.archived)
        {
            return;
        }
        // Test seam: a drain held after it read the chat as live, so the
        // archive (and its interrupt) can land before it dispatches.
        while sessions.agent_tokens().manager_status().test_hook("queue_drain_after_archive_check", &handle.chat_id) {
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
        let _delivery = handle.delivery_lock.lock().await;
        if !self.recover_queued_steers(handle, &sessions) {
            tracing::debug!(chat = %handle.chat_id, "queue drain stopped: a queued steer could not be recovered");
            return;
        }
        self.recover_interrupted_deliveries(handle);
        // A handed-off predecessor never runs a user message: what reached it
        // after the hand-off goes to the successor, paused queue or not.
        let handed_off = match self.forward_queue_to_successor(handle, None).await {
            QueueForward::NotHandedOff => false,
            QueueForward::Done => {
                handle.forward_failures.store(0, Ordering::Release);
                true
            }
            QueueForward::Held => return,
            QueueForward::Retry => {
                self.retry_queue_forward_later(handle);
                return;
            }
        };
        // An archived side chat's queue is dropped by the side-chat reaper,
        // never delivered. Archiving interrupts the turn first, and that
        // turn's end kicks a drain which, without this, could start the
        // follow-up as a fresh turn before the reaper takes the row (C46).
        if self.is_archived_side_chat(&handle.chat_id) {
            return;
        }
        loop {
            let head = match handle.doc.read_queue() {
                Ok(rows) => {
                    // Held notes wait for work: they never revive a chat and
                    // never block the rows behind them.
                    let rows: Vec<_> = rows.into_iter().filter(|row| !is_held_row(row)).collect();
                    if rows.iter().any(|row| !row.text.starts_with(mast_proto::SYSTEM_MESSAGE_PREFIX)) {
                        self.restore_final_archived_worker(&handle.chat_id);
                    }
                    if handle.queue_paused.load(Ordering::Acquire) {
                        #[cfg(debug_assertions)]
                        handle.paused_drain_tx.send_modify(|count| *count = count.wrapping_add(1));
                        return;
                    }
                    match rows.into_iter().next() {
                        Some(head) => head,
                        None => return,
                    }
                }
                Err(error) => {
                    tracing::warn!(chat = %handle.chat_id, %error, "reading queue for drain failed");
                    return;
                }
            };
            match &head.delivery_gate {
                Some(QueueDeliveryGate::Editing {
                    lease_id,
                    owner_device_id,
                    expires_at_ms,
                    base_text_hash,
                    ..
                }) if *expires_at_ms <= now_ms() => {
                    let review = self.review_after_queue_edit_expires(
                        &head, lease_id, owner_device_id, base_text_hash,
                    );
                    if let Err(error) = handle.doc.set_queued_delivery_gate(&head.id, Some(&review)) {
                        tracing::warn!(chat = %handle.chat_id, %error, "setting queue review gate failed");
                        return;
                    }
                    handle.publish_queue();
                    self.save_snapshot(handle);
                    return;
                }
                Some(QueueDeliveryGate::Editing {
                    lease_id,
                    expires_at_ms,
                    ..
                }) => {
                    self.arm_queue_edit_expiry(handle, &head.id, lease_id, *expires_at_ms);
                    return;
                }
                // Waits on the user's confirmation (the reason is on the row).
                Some(
                    QueueDeliveryGate::ReviewRequired { .. }
                    | QueueDeliveryGate::InstructionContextResetRequired { .. },
                ) => return,
                // Filtered out of the head selection above.
                Some(QueueDeliveryGate::HeldUntilWork { .. }) | None => {}
            }
            // A row that reached a handed-off chat after the forward above
            // read its queue waits for the next forward, never runs here.
            if handed_off && self.is_forwardable_row(&handle.chat_id, &head) {
                self.retry_queue_forward_later(handle);
                return;
            }
            // In flight, not just Working: an agent parked on a question owns
            // the turn too, and the composer queues on the same reading. Taking
            // `AwaitingInput` for idle would send the follow-up as a fresh turn
            // and abandon the question.
            if sessions.turn_in_flight(&handle.chat_id)
                || sessions.has_queued_steer_recovery(&handle.chat_id)
            {
                return; // All queued messages wait, including rows from older clients.
            }
            // Ownership can change while this drain waits for a turn. Do not
            // take a row after this device has ceased to be its host.
            if !self.is_host(&handle.chat_id) {
                return;
            }
            if !retry_held
                && matches!(
                    self.inner.store.quota_attempt_state(&head.id),
                    Ok(Some(mast_sync::QuotaAttemptState::Held))
                )
            {
                return;
            }
            let Some(_dispatch) = sessions.reserve_queue_dispatch(&handle.chat_id).await else { return; };
            let send = QueueSend::NextTurn;
            let pin = handle.doc.queued_instructions(&head.id);
            let confirmed = handle.doc.queued_context_reset_confirmed(&head.id);
            // Take it only once we know it is going out — a row that stays in
            // the queue on a failed send is recoverable; a vanished one is not.
            self.note_dispatching(&handle.chat_id, &head.id);
            let item = match self.take_queue_row_for_delivery(handle, &head.id) {
                Ok(Some(item)) => item,
                Ok(None) => {
                    self.note_dispatch_failed(&handle.chat_id, &head.id);
                    return;
                }
                Err(error) => {
                    self.note_dispatch_failed(&handle.chat_id, &head.id);
                    tracing::warn!(chat = %handle.chat_id, %error, "taking queue head failed");
                    return;
                }
            };
            handle.publish_queue();
            if self.simulated_crash_after_take(&handle.chat_id) {
                // The process dies after the take and the fold claim, so the
                // released rows carry claims too.
                let revision = pin.as_ref().map(|pin| pin.revision_id.clone());
                self.claim_release_rows(
                    handle, item.source_chat_id.as_deref(), revision.as_deref(), Some(&item.id), Some(&item.text), true,
                );
                return;
            }
            if let Err(err) = self
                .dispatch_queued(handle, &item, pin.clone(), confirmed, send)
                .await
            {
                tracing::warn!(chat = %handle.chat_id, error = %err, "queued send failed");
                // A context reset waiting on the user gates the row itself
                // (durable, visible, head-of-line); anything else pauses the
                // queue as before.
                let gated = restore_queued(handle, 0, &item, pin.as_ref(), confirmed, Some(&err));
                self.settle_restore(handle, &item.id);
                if let EngineError::QuotaHeld(reason) = &err {
                    handle.note_quota_hold(&item.id, reason);
                }
                if !gated && !matches!(err, EngineError::QuotaHeld(_) | EngineError::ProviderTurnBusy) {
                    handle.queue_paused.store(true, Ordering::Release);
                }
                return;
            }
        }
    }

    /// Stop the active turn without treating the resulting Idle transition as
    /// permission to release the next queued message. The same lock used by
    /// drains closes the race between clicking Cancel and the status watcher.
    async fn interrupt_and_pause_queue(
        &self,
        sessions: &SessionsEngine,
        handle: &Arc<ChatDocHandle>,
    ) -> Result<bool, EngineError> {
        let _drain = handle.drain_lock.lock().await;
        if !sessions.turn_in_flight(&handle.chat_id) {
            return Ok(false);
        }
        handle.queue_paused.store(true, Ordering::Release);
        match sessions.interrupt(&handle.chat_id).await {
            Ok(true) => Ok(true),
            Ok(false) => {
                handle.queue_paused.store(false, Ordering::Release);
                Ok(false)
            }
            Err(err) => {
                handle.queue_paused.store(false, Ordering::Release);
                Err(err)
            }
        }
    }

    /// Send one taken queue row. `pin` is the instruction revision the row
    /// captured at queue time; it is delivered exactly (never a newer one).
    /// `reset_confirmed`: the user confirmed a context reset for this row.
    async fn dispatch_queued(
        &self,
        handle: &Arc<ChatDocHandle>,
        item: &QueuedMessage,
        pin: Option<InstructionRevisionPin>,
        reset_confirmed: bool,
        send: QueueSend,
    ) -> Result<(), EngineError> {
        // A user row or an agent note that starts or steers a turn takes the
        // held notes (and its sender's ordinary ones) with it.
        let revision = pin.as_ref().map(|pin| pin.revision_id.clone());
        let fold = self.claim_release_rows(
            handle, item.source_chat_id.as_deref(), revision.as_deref(), Some(&item.id), Some(&item.text), true,
        );
        let delivered = self.dispatch_queued_unsettled(handle, item, pin, reset_confirmed, send, &fold).await;
        if delivered.is_err() {
            if !fold.is_empty() {
                if let Err(error) = handle.doc.restore_folded_rows(&fold) {
                    tracing::warn!(chat = %handle.chat_id, %error, "released rows not restored");
                }
                handle.publish_queue();
            }
            return delivered;
        }
        // Accepted: the released rows land now, each as its own message, and
        // only then are their claims cleared. A crash in between leaves claims
        // with no transcript entry, which recovery restores behind review.
        self.write_folded_rows(handle, &fold, Some(&item.id));
        for row in &fold {
            if let Err(error) = handle.doc.clear_delivery_claim(&row.id) {
                tracing::warn!(chat = %handle.chat_id, row = %row.id, %error, "released claim not cleared");
            }
        }
        // The message is in the transcript (or deliberately discarded): the
        // claim taken with the row has done its job. A failure here is
        // harmless; the next recovery pass sees the landed message and settles.
        if let Err(error) = handle.doc.clear_delivery_claim(&item.id) {
            tracing::warn!(chat = %handle.chat_id, %error, "settling a queue delivery claim failed");
        }
        Ok(())
    }

    /// A taken row's delivery claim outlives the process that took it. At the
    /// start of a drain (nothing in this process is delivering: the drain and
    /// delivery locks are held by every taker), each open claim is either
    /// settled (its row is queued, or its message reached the transcript) or
    /// was interrupted before the message landed. An interrupted one goes back
    /// to the head of the queue behind a review gate with a visible notice:
    /// whether the agent saw it cannot be known, so the user decides.
    fn recover_interrupted_deliveries(&self, handle: &ChatDocHandle) {
        // A claim this build cannot read back is reported and left alone: it
        // may belong to another device or build, and its payload is not logged.
        // Warned once per process and live claim: the claim stays, so every
        // drain would otherwise repeat it. The set is pruned to the claims
        // still present on each pass, so it holds only live records.
        static REPORTED: OnceLock<Mutex<UnreadableClaimReports>> = OnceLock::new();
        let unreadable = handle.doc.unreadable_delivery_claim_ids();
        let fresh = lock(REPORTED.get_or_init(Default::default)).newly_reported(&handle.chat_id, &unreadable);
        for id in fresh {
            tracing::warn!(chat = %handle.chat_id, message = %id, "skipping a queue delivery claim that could not be read");
        }
        let claims = match handle.doc.delivery_claims() {
            Ok(claims) if !claims.is_empty() => claims,
            Ok(_) => return,
            Err(error) => {
                tracing::warn!(chat = %handle.chat_id, %error, "reading queue delivery claims failed");
                return;
            }
        };
        // Test seam: the "crashed" process does not get to recover anything.
        if self.simulated_crash_after_take(&handle.chat_id) {
            return;
        }
        // An unreadable transcript says nothing about what landed: leave every
        // claim for the next pass rather than calling a delivered message lost.
        let landed: HashSet<String> = match handle.doc.read_entries() {
            Ok(entries) => entries
                .into_iter()
                .filter(|entry| entry.role == MessageRole::User)
                .map(|entry| entry.id)
                .collect(),
            Err(error) => {
                tracing::warn!(chat = %handle.chat_id, %error, "reading the transcript for queue delivery recovery failed");
                return;
            }
        };
        let now = now_ms();
        let mut restored = false;
        let mut earliest_foreign_expiry: Option<i64> = None;
        // Rows go to the head one at a time, so walk newest first to keep the
        // order they were queued in.
        for claim in claims.into_iter().rev() {
            let id = &claim.item.id;
            // This device's earlier process is gone. Another device may still
            // be mid-dispatch (hosting moved), so its claim waits out a grace
            // period before it counts as interrupted.
            if claim.claimed_by != self.inner.config.device_id
                && now.saturating_sub(claim.claimed_at_ms) < FOREIGN_DELIVERY_CLAIM_GRACE_MS
            {
                let expiry = claim.claimed_at_ms.saturating_add(FOREIGN_DELIVERY_CLAIM_GRACE_MS);
                earliest_foreign_expiry = Some(earliest_foreign_expiry.map_or(expiry, |at| at.min(expiry)));
                continue;
            }
            if matches!(self.inner.store.quota_attempt_state(id), Ok(Some(mast_sync::QuotaAttemptState::Held))) {
                restore_queued(handle, 0, &claim.item, claim.pin.as_ref(), claim.reset_confirmed, None);
                restored = true;
                continue;
            }
            let settled = handle.doc.has_queued_id(id)
                || handle.doc.is_recovered_steer(id)
                || handle.doc.was_discarded_steer(id)
                || landed.contains(id);
            let result = if settled {
                handle.doc.clear_delivery_claim(id).map(|_| false)
            } else {
                let gate = self.steer_recovery_gate(&claim.item, steer_recovery_lease(&new_id()));
                // One notice per interruption: the same row can be
                // interrupted again after the user reviews and resends it.
                // It commits with the restore, so a crash cannot leave a
                // restored row without it.
                let notice_id = mast_proto::derive_id(
                    &format!("{id}:{}", claim.claimed_at_ms),
                    "interrupted-delivery-recovered",
                );
                let notice = handle.system_notice_entry(
                    &notice_id,
                    "[Mast system message: A queued message was interrupted while sending. It is back in the queue and needs review before it is sent; the agent may not have received it.]",
                    now,
                );
                handle.doc.restore_interrupted_delivery(id, &gate, &notice)
            };
            match result {
                Ok(true) => restored = true,
                Ok(false) => {}
                Err(error) => {
                    tracing::warn!(chat = %handle.chat_id, message = %id, %error, "recovering an interrupted queue delivery failed");
                }
            }
        }
        if restored {
            handle.publish_queue();
            if let Err(error) = self.persist_open_chat_now(handle) {
                tracing::warn!(chat = %handle.chat_id, %error, "saving recovered queue deliveries failed");
            }
        }
        if let Some(expiry) = earliest_foreign_expiry {
            self.arm_foreign_claim_recheck(handle, expiry.saturating_sub(now).max(0) as u64 + 1_000);
        }
    }

    /// Come back for another device's delivery claim once its grace period
    /// ends, even if nothing else wakes this chat's drain by then.
    fn arm_foreign_claim_recheck(&self, handle: &ChatDocHandle, delay_ms: u64) {
        let key = format!("claims:{}", handle.chat_id);
        if !lock(&self.inner.drain_waiting).insert(key.clone()) {
            return;
        }
        let chat_id = handle.chat_id.clone();
        let host = self.clone();
        self.spawn_worker(async move {
            tokio::time::sleep(std::time::Duration::from_millis(delay_ms)).await;
            lock(&host.inner.drain_waiting).remove(&key);
            if let Ok(handle) = host.open(&chat_id) {
                host.drain_queue(&handle).await;
            }
        });
    }

    /// Test seam for a hard crash between taking a row and dispatching it:
    /// the hook makes the caller walk away, leaving only what a killed
    /// process would have left behind.
    fn simulated_crash_after_take(&self, chat_id: &str) -> bool {
        self.sessions().is_some_and(|sessions| {
            sessions.agent_tokens().manager_status().test_hook("queued_delivery_crash_after_take", chat_id)
        })
    }

    fn is_archived_side_chat(&self, chat_id: &str) -> bool {
        self.inner.workspace.get().and_then(|workspace| workspace.chat(chat_id).ok().flatten())
            .is_some_and(|chat| chat.archived && chat.is_side_chat())
    }

    async fn dispatch_queued_unsettled(
        &self,
        handle: &Arc<ChatDocHandle>,
        item: &QueuedMessage,
        pin: Option<InstructionRevisionPin>,
        reset_confirmed: bool,
        send: QueueSend,
        fold: &[QueuedMessage],
    ) -> Result<(), EngineError> {
        let Some(sessions) = self.sessions() else {
            return Err(EngineError::Other("sessions engine not wired".into()));
        };
        let chat_id = &handle.chat_id;
        let is_wake = self.inner.event_turns.is_event_message(&item.id);
        let archived = self.inner.workspace.get().and_then(|workspace| workspace.chat(chat_id).ok().flatten())
            .is_some_and(|chat| chat.archived);
        if (is_wake && archived) || self.inner.event_turns.is_discarded_message(chat_id, &item.id) {
            self.inner.event_turns.discard_queued_message(chat_id, &item.id, handle.persistence.as_ref())
                .map_err(EngineError::Other)?;
            self.inner.event_turns.clear(chat_id);
            self.inner.event_turns.schedule_prune(chat_id, &item.id);
            tracing::info!(chat = %chat_id, "discarded queued wake for archived or disabled coordinator");
            return Ok(());
        }
        if !is_wake {
            self.yield_event_turn_to_user(chat_id).await;
        }
        self.require_no_queue_recovery(chat_id)?;
        let mut queued = crate::sessions::QueuedSteer {
            item: item.clone(),
            pin: pin.clone(),
            reset_confirmed,
            note: None,
        };
        // Keep the queue row's identity when it becomes a real user message.
        // The submitting viewport learns this id from QueueMessage and can
        // therefore wait without disturbing the active turn's runway, then
        // anchor the prompt only once this exact row reaches the transcript.
        let message_id = item.id.clone();
        let prompt = queued_message_prompt(&item.text, &item.attachments);
        // The provider gets one prompt with the released rows ahead of this
        // row's text. They reach the transcript only once the caller sees the
        // delivery accepted.
        // The note keeps the row's own text on every write path, including the
        // one a quota gate defers to a later task.
        queued.note = Some(prompt.clone());
        let prompt = self.fold_prompt(fold, &prompt);
        if send == QueueSend::Steer {
            match sessions
                .steer_with_queue(chat_id, &prompt, Some(message_id.clone()), Some(queued.clone()))
                .await?
            {
                SteerOutcome::Accepted => {
                    let turns = self.inner.event_turns.clone();
                    let handle = handle.clone();
                    let _ = tokio::task::spawn_blocking(move || turns.mark_delivered(&handle, &message_id)).await;
                    return Ok(());
                },
                // The run died under us between the status read and the send;
                // fall through and start a fresh turn with it.
                SteerOutcome::NotSteerable => {}
            }
        }
        // Execution scope first (contract 6.3): a bound Chat's row is
        // validated, and its resume checked, before the live turn is
        // interrupted or anything is written, so a refused row goes back to
        // the queue without a duplicate user message.
        let validated = self.validate_bound_dispatch(chat_id).await?;
        let previous = sessions.last_request(chat_id);
        let request = self
            .request_from_chat_row(chat_id, &prompt)
            .map(|mut current| {
                if let Some(previous) = &previous {
                    // Config-less rows can't name an approval mode; keep the
                    // previous run's (a configured row wins just below).
                    current.auto_approve = previous.auto_approve;
                    current.approval_rules = previous.approval_rules;
                    current.worktree = previous.worktree.clone();
                }
                current
            })
            .or(previous);
        let Some(mut request) = request else {
            return Err(EngineError::Other(
                "no live run and no prior run config".into(),
            ));
        };
        request.prompt = prompt;
        request.resume = None; // dispatch re-derives the harness session
        request.attachments = item.attachments.clone();
        // The row says who started the turn; the last run's origin never carries over.
        request.origin = item.origin;
        // The captured revision, resolved and verified now (bounded wait while
        // it syncs). A row without one takes its Turn's revision from the
        // Execution Session in dispatch — never dropped, never the newest.
        request.instructions = match &pin {
            Some(pin) => Some(InstructionDelivery {
                envelope: self.resolve_instruction_pin(pin).await?,
                transition: InstructionTransition::Fresh,
            }),
            None => None,
        };
        self.apply_chat_approval(chat_id, &mut request);
        self.follow_manager_setting(chat_id, &mut request);
        self.restrict_manager_request(chat_id, &mut request);
        if let Some(validated) = &validated {
            pin_bound_request(chat_id, validated, &mut request)?;
        }
        sessions.preflight_resume(chat_id, &request)?;
        // Same reading of "busy" as the drain: a turn parked on a question is
        // still a turn, and it has to be stopped before this one starts.
        // The dispatch lock is held from this check through the dispatch: a
        // revival dispatches through the same lock, so it can no longer slip
        // in between "no turn in flight" and our dispatch, where the explicit
        // send would be steered into the revived run instead of replacing it.
        let dispatch_guard = sessions.lock_dispatch(chat_id).await;
        if send == QueueSend::Interrupt && sessions.turn_in_flight(chat_id) {
            sessions.interrupt(chat_id).await?;
        }
        let harness = self.harness_for_request(chat_id, &request);
        if reset_confirmed {
            sessions.confirm_context_reset(&message_id);
        }
        // Validated above; skip the chokepoint's second validation. A warm
        // NextTurn uses the same mailbox as an explicit queued steer.
        self.stamp_dispatch_source(chat_id, &request).await;
        sessions.dispatch_with_queue(chat_id, harness, request, queued, dispatch_guard).await?;
        let turns = self.inner.event_turns.clone();
        let handle = handle.clone();
        let _ = tokio::task::spawn_blocking(move || turns.mark_delivered(&handle, &message_id)).await;
        Ok(())
    }

    /// POST `{edge}/device/{host}/nudge {chatId}` when the chat's workspace row names
    /// another device as host. Best-effort: offline/edge-less engines skip silently.
    fn nudge_remote_host(&self, chat_id: &str) {
        let Some(edge) = self.inner.config.edge.clone() else {
            return;
        };
        let Some(workspace) = self.workspace() else {
            return;
        };
        let host_device = match workspace.chat(chat_id) {
            Ok(Some(chat)) => chat.device_id,
            // Unclaimed chat: whoever drains first claims it — nobody to nudge.
            _ => return,
        };
        if host_device == self.inner.config.device_id {
            return;
        }
        // Only meaningful inside a runtime (RPC handlers, executors); bare sync
        // callers (unit tests) skip rather than panic.
        let Ok(runtime) = tokio::runtime::Handle::try_current() else {
            return;
        };
        let url = format!(
            "{}/device/{}/nudge",
            edge.url.trim_end_matches('/'),
            host_device
        );
        let chat = chat_id.to_string();
        self.spawn_worker_on(&runtime, async move {
            // Fresh bearer per request — never the boot-time snapshot.
            let bearer = match edge.bearer().await {
                Ok(bearer) => bearer,
                Err(err) => {
                    tracing::warn!(chat = %chat, error = %err, "nudge skipped: token unavailable");
                    return;
                }
            };
            let send = reqwest::Client::new()
                .post(&url)
                .bearer_auth(&bearer)
                .json(&serde_json::json!({ "chatId": chat }))
                .timeout(std::time::Duration::from_secs(10))
                .send()
                .await;
            match send {
                Ok(res) if res.status().is_success() => {
                    tracing::info!(chat = %chat, device = %host_device, "host nudged");
                }
                Ok(res) => tracing::warn!(chat = %chat, device = %host_device,
                    status = res.status().as_u16(), "nudge rejected"),
                Err(err) => {
                    let err = describe_http_error(err);
                    tracing::warn!(chat = %chat, error = %err, "nudge failed (best-effort)")
                }
            }
        });
    }

    /// The chat's host device when it is NOT this engine (mirrors
    /// `nudge_remote_host`'s ownership read).
    fn remote_host_for(&self, chat_id: &str) -> Option<String> {
        let workspace = self.workspace()?;
        let host_device = match workspace.chat(chat_id) {
            Ok(Some(chat)) => chat.device_id,
            _ => return None,
        };
        (host_device != self.inner.config.device_id).then_some(host_device)
    }

    /// Durable-delivery escort for one queued command aimed at a REMOTE host:
    ///
    /// 1. push any queued attachment bytes over the peer link (retry until
    ///    they land — the relayed command must never outrun its bytes);
    /// 2. give the normal path (chat2 rows → edge → host's room) a short
    ///    grace to ack;
    /// 3. rows still not at the edge but the peer link alive → relay-forward
    ///    the entry itself ([`mast_rpc::methods::RELAY_COMMAND`]). The
    ///    host's processed ledger claims the client-minted id, so the doc
    ///    row arriving later dedupes to a no-op — exactly-once by
    ///    construction (the 2026-08-18 03:45 incident shape: nudges flowed,
    ///    rows didn't; there was no second road for the command).
    ///
    /// Stops the moment any path lands. No-op for locally-hosted chats.
    fn spawn_command_delivery(
        &self,
        chat_id: &str,
        entry: SessionCommandEntry,
        transfers: Vec<crate::uploads::AttachmentTransfer>,
    ) {
        let Ok(runtime) = tokio::runtime::Handle::try_current() else {
            return; // bare sync callers (unit tests) skip rather than panic
        };
        let host = self.clone();
        let chat = chat_id.to_string();
        self.spawn_worker_on(&runtime, async move {
            let Some(target) = host.remote_host_for(&chat) else {
                return; // local host (or no row yet claimed remotely)
            };
            if !transfers.is_empty() && !host.deliver_attachments(&chat, &transfers).await {
                return; // gave up; the drain's wait cap surfaces the failure
            }
            let mut wake = mast_sync::wake::subscribe();
            let mut online = mast_sync::wake::subscribe_online();
            let give_up = tokio::time::Instant::now() + RELAY_GIVE_UP;
            let grace_end = tokio::time::Instant::now() + ROWS_GRACE;
            while tokio::time::Instant::now() < grace_end {
                if host.rows_flushed(&chat) {
                    return; // rows on the edge — the normal path has it
                }
                tokio::time::sleep(ROWS_POLL).await;
            }
            let mut backoff = RELAY_BACKOFF_BASE;
            loop {
                if host.rows_flushed(&chat) {
                    return; // the normal path won while we were retrying
                }
                match host.relay_command(&target, &chat, &entry).await {
                    Ok(outcome) => {
                        tracing::info!(chat = %chat, device = %target, command = %entry.id,
                            outcome, "command delivered via peer relay");
                        return;
                    }
                    Err(err) => {
                        tracing::warn!(chat = %chat, device = %target, error = %err,
                            backoff_ms = backoff.as_millis() as u64,
                            "peer-relay delivery retrying");
                    }
                }
                if tokio::time::Instant::now() >= give_up {
                    tracing::warn!(chat = %chat, command = %entry.id,
                        "peer-relay delivery gave up; command remains queued in the doc");
                    return;
                }
                while wake.try_recv().is_ok() {}
                while online.try_recv().is_ok() {}
                tokio::select! {
                    _ = tokio::time::sleep(backoff) => {}
                    _ = wake.recv() => {}
                    _ = online.recv() => {}
                }
                backoff = (backoff * 2).min(RELAY_BACKOFF_CAP);
            }
        });
    }

    /// Step 1 of the escort: push staged bytes until they land (event-driven
    /// backoff), `true` on success. Re-resolves the host each attempt (a
    /// claim can move the chat).
    async fn deliver_attachments(
        &self,
        chat: &str,
        transfers: &[crate::uploads::AttachmentTransfer],
    ) -> bool {
        let mut wake = mast_sync::wake::subscribe();
        let mut online = mast_sync::wake::subscribe_online();
        let mut backoff = TRANSFER_BACKOFF_BASE;
        let deadline = tokio::time::Instant::now() + ATTACHMENT_WAIT_MAX;
        loop {
            let Some(target) = self.remote_host_for(chat) else {
                return true; // became locally hosted: bytes already here
            };
            match self.push_attachments(&target, transfers).await {
                Ok(()) => {
                    tracing::info!(chat = %chat, device = %target,
                        count = transfers.len(), "queued attachments delivered");
                    // The bytes beat the drain's next look — kick it via the
                    // durable nudge (the host's UploadCommit already kicked
                    // its local drains too).
                    self.nudge_remote_host(chat);
                    return true;
                }
                Err(TransferError::Permanent(err)) => {
                    tracing::warn!(chat = %chat, device = %target, error = %err,
                        "queued attachment transfer failed permanently");
                    return false;
                }
                Err(TransferError::Transient(err)) => {
                    tracing::warn!(chat = %chat, device = %target, error = %err,
                        backoff_ms = backoff.as_millis() as u64,
                        "queued attachment transfer retrying");
                }
            }
            if tokio::time::Instant::now() >= deadline {
                tracing::warn!(chat = %chat, "queued attachment transfer gave up (wait cap)");
                return false;
            }
            while wake.try_recv().is_ok() {}
            while online.try_recv().is_ok() {}
            tokio::select! {
                _ = tokio::time::sleep(backoff) => {}
                _ = wake.recv() => {}
                _ = online.recv() => {}
            }
            backoff = (backoff * 2).min(TRANSFER_BACKOFF_CAP);
        }
    }

    /// Every local chat2 batch acked while connected — our rows are ON the
    /// edge, and the host's own room connection will deliver them. (A room
    /// that hasn't joined keeps pre-join updates in a local buffer, so
    /// `connected` is load-bearing here, not just the empty queue.)
    fn rows_flushed(&self, chat_id: &str) -> bool {
        let handle = lock(&self.inner.handles).get(chat_id).cloned();
        handle
            .and_then(|h| lock(&h.chat2).as_ref().map(|c| c.stats()))
            .is_some_and(|s| s.connected && s.pending_pushes == 0)
    }

    /// One relay attempt: version-gate the host, then forward the entry over
    /// the peer link. Timeouts mark the link suspect (drop + redial next
    /// attempt); a host-side refusal is permanent for THIS attempt but the
    /// escort keeps retrying until the give-up cap (the refusal may be
    /// "attachments not landed yet").
    async fn relay_command(
        &self,
        target: &str,
        chat_id: &str,
        entry: &SessionCommandEntry,
    ) -> Result<&'static str, String> {
        let supported = self
            .workspace()
            .and_then(|ws| ws.read_devices().ok())
            .into_iter()
            .flatten()
            .find(|d| d.id == target)
            .and_then(|d| d.version.as_deref().and_then(mast_proto::version_triple))
            .is_some_and(|v| v >= RELAY_MIN_VERSION);
        if !supported {
            return Err("host does not support relay delivery (version gate)".into());
        }
        let links = self
            .inner
            .links
            .get()
            .ok_or_else(|| "peer links not wired".to_string())?;
        let client = links
            .client(target)
            .await
            .map_err(|e| format!("peer link: {e}"))?;
        let params = serde_json::json!({ "chatId": chat_id, "entry": entry });
        let call = client.call(mast_rpc::methods::RELAY_COMMAND, params);
        match tokio::time::timeout(RELAY_CALL_TIMEOUT, call).await {
            Err(_) => {
                links.invalidate(target);
                Err("relay call timed out; peer link suspect".into())
            }
            Ok(Err(mast_rpc::RpcError::Failed(err))) => Err(format!("host refused: {err}")),
            Ok(Err(err)) => {
                links.invalidate(target);
                Err(format!("relay call failed: {err}"))
            }
            Ok(Ok(reply)) => Ok(match reply.get("outcome").and_then(|v| v.as_str()) {
                Some("executed") => "executed",
                Some("duplicate") => "duplicate",
                Some("expired") => "expired",
                Some("superseded") => "superseded",
                _ => "accepted",
            }),
        }
    }

    /// User-driven retry (the failed-send affordance): re-kick every
    /// delivery road for a chat whose queued sends haven't been adopted —
    /// fresh chat2 socket (a zombie room is the usual suspect), host nudge,
    /// a local drain pass, and a fresh delivery escort per still-pending
    /// command with its attachment transfers re-derived from the entries'
    /// `pending://` refs (idempotent: re-pushing landed bytes re-commits the
    /// same file; the processed ledger keeps execution exactly-once).
    pub fn retry_delivery(&self, chat_id: &str) -> Result<(), EngineError> {
        self.retry_delivery_of(chat_id, None).map_err(|error| *error)
    }

    /// [`Self::retry_delivery`], re-issuing only the dead attempt of message
    /// `only` when it is given: the consent of an explicit user retry covers
    /// every message of the chat, an engine re-drive covers just its own.
    pub(crate) fn retry_delivery_of(&self, chat_id: &str, only: Option<&str>) -> Result<(), Box<EngineError>> {
        let handle = self.open(chat_id).map_err(Box::new)?;
        if let Some(chat2) = lock(&handle.chat2).as_ref() {
            chat2.redial();
        }
        self.nudge_remote_host(chat_id);
        let commands = handle.doc.read_commands().map_err(|error| Box::new(EngineError::from(error)))?;
        let pending: Vec<SessionCommandEntry> = commands
            .iter()
            .filter(|c| {
                c.status == SessionCommandStatus::Pending
                    && !self.inner.store.is_processed(&c.id).unwrap_or(false)
            })
            .cloned()
            .collect();
        for entry in pending {
            let transfers = command_transfers(&entry);
            self.spawn_command_delivery(chat_id, entry, transfers);
        }
        // Dead attempts: a Run/Steer whose user message never landed and
        // whose command can never execute again — Rejected (execute failed,
        // or the dead-command sweep terminalized it), or consumed by the
        // ledger with no outcome and not currently executing (crash between
        // mark and resolve). Exactly-once is per command ID, so a
        // user-driven retry mints a FRESH attempt: new id, same payload and
        // message id (the executor's user-entry pre-write dedupes by message
        // id). One re-issue per message — the LATEST attempt speaks for it.
        let messages = handle.doc.read_entries().unwrap_or_default();
        let message_landed = |mid: &str| messages.iter().any(|m| m.id == mid);
        let mut latest_dead: HashMap<String, &SessionCommandEntry> = HashMap::new();
        for c in &commands {
            let Some(mid) = (match &c.payload {
                SessionCommandPayload::Run { message_id, .. }
                | SessionCommandPayload::RunWithInstructions { message_id, .. }
                | SessionCommandPayload::AutoMessage { message_id, .. } => {
                    Some(message_id.as_str())
                }
                SessionCommandPayload::Steer { message_id, .. } => message_id.as_deref(),
                _ => None,
            }) else {
                continue;
            };
            if message_landed(mid) || only.is_some_and(|only| only != mid) {
                continue;
            }
            // Refused as unauthorized on a provisional Manager chat: final.
            if c.resolution.as_deref() == Some(Self::UNAUTHORIZED_FIRST_MESSAGE) {
                continue;
            }
            let dead = match c.status {
                // Rejected: execute failed or the sweep terminalized a crash
                // window. Expired: the entry outlived its TTL undelivered —
                // an explicit user retry is exactly the consent to re-send.
                SessionCommandStatus::Rejected | SessionCommandStatus::Expired => true,
                SessionCommandStatus::Pending => {
                    self.inner.store.is_processed(&c.id).unwrap_or(false)
                        && !lock(&self.inner.executing).contains(&c.id)
                }
                _ => false,
            };
            if !dead {
                continue;
            }
            // A LIVE pending attempt for the same message (queued or being
            // escorted above) makes a re-issue a duplicate — skip.
            let live_attempt = commands.iter().any(|o| {
                o.id != c.id
                    && o.status == SessionCommandStatus::Pending
                    && !self.inner.store.is_processed(&o.id).unwrap_or(false)
                    && match (&o.payload, &c.payload) {
                        (
                            SessionCommandPayload::Run { message_id: a, .. }
                            | SessionCommandPayload::RunWithInstructions { message_id: a, .. },
                            SessionCommandPayload::Run { message_id: b, .. }
                            | SessionCommandPayload::RunWithInstructions { message_id: b, .. },
                        ) => a == b,
                        (
                            SessionCommandPayload::Steer { message_id: a, .. },
                            SessionCommandPayload::Steer { message_id: b, .. },
                        ) => a == b,
                        (
                            SessionCommandPayload::AutoMessage { message_id: a, .. },
                            SessionCommandPayload::AutoMessage { message_id: b, .. },
                        ) => a == b,
                        _ => false,
                    }
            });
            if live_attempt {
                continue;
            }
            match latest_dead.entry(mid.to_string()) {
                std::collections::hash_map::Entry::Occupied(mut slot) => {
                    if c.issued_at > slot.get().issued_at {
                        slot.insert(c);
                    }
                }
                std::collections::hash_map::Entry::Vacant(slot) => {
                    slot.insert(c);
                }
            }
        }
        for old in latest_dead.values() {
            if old.status == SessionCommandStatus::Pending {
                // Terminalize the consumed-but-dead original so the doc tells
                // the truth and the next retry pass doesn't see it again.
                self.resolve_command(
                    &handle,
                    &old.id,
                    SessionCommandStatus::Rejected,
                    Some("interrupted before completion — superseded by retry"),
                );
            }
            let now = now_ms();
            let reissue = SessionCommandEntry {
                id: new_id(),
                payload: old.payload.clone(),
                issued_by: self.inner.config.device_id.clone(),
                issued_at: now,
                based_on: messages.last().map(|m| CommandBasedOn {
                    turn_id: Some(m.id.clone()),
                    frontier: None,
                }),
                expires_at: Some(now + COMMAND_DEFAULT_TTL_MS),
                status: SessionCommandStatus::Pending,
                resolution: None,
                source_chat_id: old.source_chat_id.clone(),
            };
            tracing::info!(chat = %chat_id, old = %old.id, new = %reissue.id,
                "retry re-issues a dead send attempt");
            self.queue_command_reviving(&handle, chat_id, &reissue, true).map_err(Box::new)?;
            let transfers = command_transfers(&reissue);
            self.spawn_command_delivery(chat_id, reissue, transfers);
        }
        // Locally-hosted (or already-synced) commands: a drain pass is the
        // whole retry.
        if tokio::runtime::Handle::try_current().is_ok() {
            let host = self.clone();
            let handle = handle.clone();
            self.spawn_worker(async move { host.drain_commands(&handle).await });
        }
        Ok(())
    }

    /// Host side of [`mast_rpc::methods::RELAY_COMMAND`]: evaluate the
    /// forwarded entry against OUR doc (dedupe/TTL/supersede rules apply
    /// unchanged), claim its client-minted id in the processed ledger, then
    /// execute. The claim is what makes the doc row arriving later — over
    /// chat2 sync — a no-op in the drain: exactly-once across both roads.
    pub async fn ingest_relayed_command(
        &self,
        chat_id: &str,
        entry: SessionCommandEntry,
    ) -> Result<&'static str, EngineError> {
        let handle = self.open(chat_id)?;
        // A provisional Manager chat takes no message from another device; its
        // own launch queues locally and is never relayed.
        if self.provisional_launch_ids(chat_id).is_some()
            && matches!(
                entry.payload,
                SessionCommandPayload::Run { .. }
                    | SessionCommandPayload::RunWithInstructions { .. }
                    | SessionCommandPayload::Steer { .. }
            )
        {
            return Err(EngineError::Other(
                "this Manager has not started yet; start it from the project's Manager row".into(),
            ));
        }
        // The sender sequences attachment transfers BEFORE the relay; refuse
        // (retryably) rather than run without the images.
        if !self.missing_attachments(&entry).is_empty() {
            return Err(EngineError::Other("attachments not landed yet".into()));
        }
        // Same for a pinned instruction revision still syncing: never run
        // without it (the doc road's drain gate waits for it too).
        if let SessionCommandPayload::RunWithInstructions { instructions, .. } = &entry.payload
            && instruction_delivery::resolve_pin(
                self.instruction_registry().as_deref(),
                instructions,
            ) == PinResolution::Missing
        {
            return Err(EngineError::Other(
                "instruction revision not synced yet".into(),
            ));
        }
        let sessions = self
            .sessions()
            .ok_or_else(|| EngineError::Other("executor unavailable".into()))?;
        let commands = handle.doc.read_commands()?;
        let messages = handle.doc.read_entries().unwrap_or_default();
        // A quota hold notice is not a turn: it must not make a held command's
        // reference look past.
        let current_turn_id = messages.iter().rev()
            .find(|message| !message.id.starts_with("provider-quota-hold:"))
            .map(|message| message.id.clone());
        let turn_is_past = |turn_id: &str| messages.iter().any(|m| m.id == turn_id);
        let is_processed = |id: &str| self.inner.store.is_processed(id).unwrap_or(false);
        let disposition = evaluate_command(
            &entry,
            &EvaluationContext {
                is_processed: &is_processed,
                now_ms: now_ms(),
                entries: &commands,
                current_turn_id: current_turn_id.as_deref(),
                turn_is_past: &turn_is_past,
            },
        );
        if matches!(disposition, CommandDisposition::Skip) {
            return Ok("duplicate");
        }
        let _dispatch = if matches!(disposition, CommandDisposition::Execute)
            && Self::command_claims_dispatch(&entry.payload)
        {
            Some(sessions.reserve_dispatch(chat_id).await.ok_or(EngineError::WorkerSwapInProgress)?)
        } else { None };
        // Provider turns pass the quota gate like the drain's: a hold leaves
        // the command unprocessed and queued here, so the wake re-drives it.
        let gated = sessions.has_turn_quota()
            && disposition == CommandDisposition::Execute
            && Self::is_quota_gated(&entry.payload);
        if gated {
            // This command, or one queued before it, is already held: the
            // drain owns the queue order and the wake.
            let held_ahead = commands.iter().any(|queued| {
                queued.status == SessionCommandStatus::Pending
                    && !is_processed(&queued.id)
                    && matches!(
                        self.inner.store.quota_attempt_state(&queued.id),
                        Ok(Some(mast_sync::QuotaAttemptState::Held))
                    )
            });
            if held_ahead {
                self.queue_held_relay(&handle, &entry)?;
                return Ok("held");
            }
        }
        // In-flight claim first (the drain's dead-command sweep must see this
        // id as alive, not crashed, while the execute below runs).
        if !lock(&self.inner.executing).insert(entry.id.clone()) {
            return Ok("duplicate");
        }
        // A drain can finish this id between the evaluation and the claim.
        if gated && is_processed(&entry.id) {
            lock(&self.inner.executing).remove(&entry.id);
            return Ok("duplicate");
        }
        // Claim BEFORE executing (the drain's own mark-before-execute rule),
        // except for gated commands: admission marks them in its own claim.
        let marked = if gated { Ok(true) } else { self.inner.store.mark_processed(&entry.id) };
        let result = match marked {
            Err(err) => Err(err.into()),
            Ok(false) => Ok("duplicate"),
            Ok(true) => match disposition {
                CommandDisposition::Skip => Ok("duplicate"),
                CommandDisposition::Expired => Ok("expired"),
                CommandDisposition::Superseded => Ok("superseded"),
                CommandDisposition::Execute => {
                    let _work = Self::command_has_worker_work(&entry.payload).then(|| {
                        let work = handle.admit_relayed_work();
                        self.restore_final_archived_worker(chat_id);
                        work
                    });
                    let delivery = self.execute(&sessions, &handle, &entry);
                    if gated {
                        let outcome = crate::quota_admission::DELIVERY_COMMAND
                            .scope(entry.id.clone(), delivery)
                            .await;
                        self.settle_gated_relay(&handle, &entry, outcome)
                    } else {
                        delivery.await.map(|_| "executed")
                    }
                }
            },
        };
        lock(&self.inner.executing).remove(&entry.id);
        result
    }

    /// Keep a held relayed command in this chat's own queue, saved to disk
    /// before the sender is told, so a restart still has something to wake.
    fn queue_held_relay(
        &self,
        handle: &Arc<ChatDocHandle>,
        entry: &SessionCommandEntry,
    ) -> Result<(), EngineError> {
        let queued = SessionCommandEntry {
            status: SessionCommandStatus::Pending,
            resolution: None,
            ..entry.clone()
        };
        // Saved even when the row was already queued: a retry after a failed
        // save must still make it durable before the sender is told.
        handle.doc.queue_command(&queued)?;
        self.persist_open_chat_now(handle)
    }

    /// The outcome of a relayed command that went through the quota gate.
    /// Held work stays unprocessed and queued; anything else is processed now.
    fn settle_gated_relay<T>(
        &self,
        handle: &Arc<ChatDocHandle>,
        entry: &SessionCommandEntry,
        outcome: Result<T, EngineError>,
    ) -> Result<&'static str, EngineError> {
        match outcome {
            Err(held @ (EngineError::QuotaHeld(_) | EngineError::ProviderTurnBusy)) => {
                if let EngineError::QuotaHeld(reason) = &held {
                    handle.note_quota_hold(&entry.id, reason);
                }
                self.queue_held_relay(handle, entry)?;
                Ok("held")
            }
            Err(EngineError::QuotaAlreadyClaimed) => {
                self.inner.store.mark_processed(&entry.id)?;
                Ok("duplicate")
            }
            other => {
                self.inner.store.mark_processed(&entry.id)?;
                other.map(|_| "executed")
            }
        }
    }

    /// One transfer attempt: chunked `UploadChunk` + `UploadCommit` straight
    /// over the peer link (same wire the UI's legacy path used, so old and
    /// new engines interoperate). Timeouts mark the link suspect —
    /// `invalidate` drops the cached socket so the retry dials fresh instead
    /// of feeding a zombie pipe forever (2026-08-19 incident).
    async fn push_attachments(
        &self,
        target: &str,
        transfers: &[crate::uploads::AttachmentTransfer],
    ) -> Result<(), TransferError> {
        use TransferError::{Permanent, Transient};
        let Some(links) = self.inner.links.get() else {
            return Err(Permanent("peer links not wired".into()));
        };
        let Some(uploads) = self.inner.uploads.get() else {
            return Err(Permanent("uploads not wired".into()));
        };
        let client = links
            .client(target)
            .await
            .map_err(|e| Transient(format!("peer link: {e}")))?;
        for transfer in transfers {
            // Bytes come from the uploads jail only — a transfer names an
            // upload identity, never an arbitrary path.
            let source = uploads.pending_target(&transfer.upload_id, &transfer.file_name);
            let bytes = tokio::fs::read(&source)
                .await
                .map_err(|e| Permanent(format!("staged attachment missing: {e}")))?;
            // Progress entry for the sender's thumbnail ring, updated per
            // landed chunk. The guard retires it on EVERY exit — commit,
            // timeout, refusal — so a dead attempt falls back to the
            // indeterminate spinner and the retry re-publishes from 0.
            let total = bytes.len() as u64;
            self.transfer_progress_set(&transfer.upload_id, &transfer.file_name, 0, total);
            let _progress = TransferProgressGuard {
                host: self,
                upload_id: &transfer.upload_id,
            };
            let b64 = base64::engine::general_purpose::STANDARD.encode(&bytes);
            let mut start = 0usize;
            let mut seq = 0u64;
            loop {
                let end = (start + TRANSFER_CHUNK_B64).min(b64.len());
                let params = serde_json::json!({
                    "uploadId": transfer.upload_id, "seq": seq, "data": &b64[start..end],
                });
                let call = client.call(mast_rpc::methods::UPLOAD_CHUNK, params);
                match tokio::time::timeout(TRANSFER_CHUNK_TIMEOUT, call).await {
                    Err(_) => {
                        links.invalidate(target);
                        return Err(Transient("chunk push timed out; peer link suspect".into()));
                    }
                    Ok(Err(mast_rpc::RpcError::Failed(err))) => {
                        return Err(Permanent(format!("host refused chunk: {err}")));
                    }
                    Ok(Err(err)) => {
                        links.invalidate(target);
                        return Err(Transient(format!("chunk push failed: {err}")));
                    }
                    Ok(Ok(_)) => {}
                }
                start = end;
                seq += 1;
                // b64 → raw: 4 chars carry 3 bytes; min-clamp absorbs the
                // final chunk's padding overshoot.
                let done = ((start as u64) * 3 / 4).min(total);
                self.transfer_progress_set(&transfer.upload_id, &transfer.file_name, done, total);
                if start >= b64.len() {
                    break;
                }
            }
            let params = serde_json::json!({
                "uploadId": transfer.upload_id, "fileName": transfer.file_name,
            });
            let call = client.call(mast_rpc::methods::UPLOAD_COMMIT, params);
            match tokio::time::timeout(TRANSFER_COMMIT_TIMEOUT, call).await {
                Err(_) => {
                    links.invalidate(target);
                    return Err(Transient("commit timed out; peer link suspect".into()));
                }
                Ok(Err(mast_rpc::RpcError::Failed(err))) => {
                    return Err(Permanent(format!("host refused commit: {err}")));
                }
                Ok(Err(err)) => {
                    links.invalidate(target);
                    return Err(Transient(format!("commit failed: {err}")));
                }
                Ok(Ok(_)) => {}
            }
        }
        Ok(())
    }

    fn tool_blob_cache_path(&self, key: &ToolBlobKey<'_>) -> std::path::PathBuf {
        self.inner
            .store
            .root()
            .join(TOOL_BLOB_CACHE_DIR)
            .join(key.chat_id)
            .join(key.cache_name)
    }

    /// Read a host-local full tool payload. Unlike the best-effort edge copy,
    /// this survives app restarts and makes the transcript retry useful while
    /// offline or before an upload has landed.
    pub(crate) fn cached_tool_blob(&self, blob_ref: &str) -> Result<Option<String>, EngineError> {
        let key = parse_tool_blob_ref(blob_ref)?;
        let path = self.tool_blob_cache_path(&key);
        match std::fs::read_to_string(path) {
            Ok(text) => Ok(Some(text)),
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(None),
            Err(err) => Err(err.into()),
        }
    }

    /// Persist one local blob atomically. Exposed to the RPC handler so an
    /// older chat recovered from its run journal is backfilled on first read.
    pub(crate) fn cache_tool_blob(&self, blob_ref: &str, text: &str) -> Result<(), EngineError> {
        let key = parse_tool_blob_ref(blob_ref)?;
        let path = self.tool_blob_cache_path(&key);
        let Some(parent) = path.parent() else {
            return Err(EngineError::Other(
                "tool blob cache path has no parent".into(),
            ));
        };
        std::fs::create_dir_all(parent)?;
        let tmp = parent.join(format!(".{}.tmp-{}", key.cache_name, new_id()));
        let publish = std::fs::write(&tmp, text).and_then(|()| std::fs::rename(&tmp, &path));
        if let Err(err) = publish {
            let _ = std::fs::remove_file(tmp);
            return Err(err.into());
        }
        Ok(())
    }

    /// Upload a tool result's full output/diff to the R2 sidecar
    /// (`PUT {edge}/blob/{chatId}/{partId}[.diff]`, docs/chat2-sync.md A2).
    /// The local durable copy is written first; the edge mirror stays
    /// fire-and-forget and never blocks or fails the run.
    pub fn upload_tool_sidecar(&self, chat_id: &str, payload: mast_doc::SidecarPayload) {
        let output_ref = format!("{chat_id}/{}", payload.part_id);
        if let Some(output) = &payload.output
            && let Err(err) = self.cache_tool_blob(&output_ref, output)
        {
            tracing::warn!(blob_ref = %output_ref, error = %err, "tool sidecar local cache failed");
        }
        let diff_ref = format!("{output_ref}.diff");
        let diff_json = payload
            .diff
            .as_ref()
            .and_then(|diff| serde_json::to_string(diff).ok());
        if let Some(diff) = &diff_json
            && let Err(err) = self.cache_tool_blob(&diff_ref, diff)
        {
            tracing::warn!(blob_ref = %diff_ref, error = %err, "tool sidecar local cache failed");
        }

        let Some(edge) = self.inner.config.edge.clone() else {
            return;
        };
        let Ok(runtime) = tokio::runtime::Handle::try_current() else {
            return; // bare sync callers (unit tests) skip rather than panic
        };
        let http = self.inner.http.clone();
        let base = format!(
            "{}/blob/{}/{}",
            edge.url.trim_end_matches('/'),
            chat_id,
            encode_part_segment(&payload.part_id)
        );
        self.spawn_worker_on(&runtime, async move {
            let Ok(bearer) = edge.bearer().await else {
                return; // token unavailable; serve the local summary
            };
            let mut puts: Vec<(String, &'static str, Vec<u8>)> = Vec::new();
            if let Some(output) = &payload.output {
                puts.push((
                    base.clone(),
                    "text/plain; charset=utf-8",
                    output.clone().into_bytes(),
                ));
            }
            if let Some(json) = diff_json {
                puts.push((
                    format!("{base}.diff"),
                    "application/json",
                    json.into_bytes(),
                ));
            }
            for (url, content_type, body) in puts {
                let sent = http
                    .put(&url)
                    .bearer_auth(&bearer)
                    .header("content-type", content_type)
                    .body(body)
                    .send()
                    .await;
                match sent {
                    Ok(res) if res.status().is_success() => {}
                    Ok(res) => tracing::warn!(url, status = res.status().as_u16(),
                        "tool sidecar upload rejected"),
                    Err(err) => {
                        let err = describe_http_error(err);
                        tracing::warn!(url, error = %err, "tool sidecar upload failed (best-effort)")
                    }
                }
            }
        });
    }

    /// Fetch a sidecar blob by its doc-resident ref (`{chatId}/{partId}` or
    /// `…​.diff`) — the UI's lazy "Show full output" path, served over RPC
    /// because the UI crate has no HTTP client or edge bearer.
    pub async fn fetch_tool_blob(&self, blob_ref: &str) -> Result<String, EngineError> {
        if let Some(text) = self.cached_tool_blob(blob_ref)? {
            return Ok(text);
        }
        let key = parse_tool_blob_ref(blob_ref)?;
        let Some(edge) = self.inner.config.edge.clone() else {
            return Err(EngineError::Other("offline: no edge configured".into()));
        };
        let bearer = edge.bearer().await?;
        let url = format!(
            "{}/blob/{}/{}",
            edge.url.trim_end_matches('/'),
            key.chat_id,
            encode_part_segment(key.cache_name)
        );
        let res = self
            .inner
            .http
            .get(&url)
            .bearer_auth(&bearer)
            .send()
            .await
            .map_err(|e| {
                EngineError::Other(format!("sidecar fetch failed: {}", describe_http_error(e)))
            })?;
        if !res.status().is_success() {
            return Err(EngineError::Other(format!(
                "sidecar fetch: HTTP {}",
                res.status().as_u16()
            )));
        }
        let text = res.text().await.map_err(|e| {
            EngineError::Other(format!(
                "sidecar body read failed: {}",
                describe_http_error(e)
            ))
        })?;
        // A remote read heals this device's cache, so repeat disclosure is
        // instant and remains available offline.
        if let Err(err) = self.cache_tool_blob(blob_ref, &text) {
            tracing::warn!(%blob_ref, error = %err, "tool sidecar cache backfill failed");
        }
        Ok(text)
    }

    /// §2.2 writer discipline: we host a chat iff its workspace row's `deviceId` is
    /// ours; a chat with no row is claimable (claim-on-first-command). Without a
    /// wired workspace host (bare-DocHost tests) every open chat is ours — M2's
    /// behavior, now the degenerate case.
    /// Messages queued (not yet sent) in the chat; 0 when another device
    /// hosts it or its queue can't be read.
    pub fn queued_count(&self, chat_id: &str) -> usize {
        if !self.is_host(chat_id) {
            return 0;
        }
        self.open(chat_id)
            .ok()
            .and_then(|handle| handle.doc.read_queue().ok())
            .map_or(0, |queue| queue.len())
    }

    /// Read the live document or its persisted snapshot without opening a
    /// session, joining a room, or starting command drains.
    pub(crate) fn scheduled_run_doc(
        &self,
        chat_id: &str,
    ) -> Result<Option<Arc<SessionDoc>>, EngineError> {
        if let Some(handle) = self.loaded(chat_id) {
            return Ok(Some(handle.doc.clone()));
        }
        let Some(snapshot) = self.inner.store.load_snapshot(chat_id)? else {
            return Ok(None);
        };
        let raw = loro::LoroDoc::new();
        raw.import(&snapshot)
            .map_err(|error| EngineError::Other(format!("snapshot import failed: {error}")))?;
        Ok(Some(Arc::new(SessionDoc::from_doc(raw))))
    }

    /// Inspect an open doc or its local snapshot without opening a session,
    /// joining a room, or draining pending commands during a cleanup preview.
    pub(crate) fn has_queued_turn(&self, chat_id: &str) -> Result<bool, EngineError> {
        if self.sessions().is_some_and(|sessions| sessions.has_queued_steer_recovery(chat_id)) {
            return Ok(true);
        }
        match self.scheduled_run_doc(chat_id)? {
            Some(doc) => Self::session_doc_has_queued_turn(&doc),
            None => Ok(false),
        }
    }

    pub(crate) fn session_doc_has_queued_turn(doc: &SessionDoc) -> Result<bool, EngineError> {
        Ok(doc.read_queue()?.iter().any(|row| !is_held_row(row))
            || doc.read_commands()?.iter().any(Self::pending_worker_command))
    }

    fn pending_worker_command(command: &SessionCommandEntry) -> bool {
        command.status == SessionCommandStatus::Pending && Self::command_has_worker_work(&command.payload)
    }

    /// When the user archived `chat_id`, if they did: an explicit archive
    /// (setChatArchived, archive_chat) is their stop signal, so worker work
    /// issued before it waits for an un-archive instead of reviving the chat.
    /// `None` for a live chat and for archives that are not a stop: a side
    /// chat (retired for good elsewhere), a hand-off's predecessor
    /// (`superseded_by`, forwards to the successor), a swapped-out worker
    /// (`worker_swap_completed_to`, forwards likewise), a final hand-back
    /// (restored by new work), and an archive with no stamp of its own
    /// (standing-role rotation, or a backfilled time).
    fn explicit_archive_time(&self, chat_id: &str) -> Option<i64> {
        let workspace = self.workspace()?;
        let chat = workspace.chat(chat_id).ok().flatten()?;
        if !chat.archived
            || chat.is_side_chat()
            || workspace.superseded_by(chat_id).is_some()
            || crate::credit_fallback::worker_swap_completed_to(workspace, chat_id).is_some()
            || workspace.chat_archived_by_final_handback(chat_id)
        {
            return None;
        }
        workspace.chat_archived_since(chat_id)
    }

    fn command_has_worker_work(payload: &SessionCommandPayload) -> bool {
        matches!(
            payload,
            SessionCommandPayload::Run { .. }
                | SessionCommandPayload::RunWithInstructions { .. }
                | SessionCommandPayload::Steer { .. }
                | SessionCommandPayload::RespondInput { .. }
                | SessionCommandPayload::RetryProviderTurn { .. }
        )
    }

    /// Commands that start or feed a provider turn, so pass the quota gate.
    fn is_quota_gated(payload: &SessionCommandPayload) -> bool {
        matches!(
            payload,
            SessionCommandPayload::Run { .. }
                | SessionCommandPayload::RunWithInstructions { .. }
                | SessionCommandPayload::Steer { .. }
                | SessionCommandPayload::AutoMessage { .. }
                | SessionCommandPayload::RespondInput { .. }
                | SessionCommandPayload::RetryProviderTurn { .. }
        )
    }

    fn command_claims_dispatch(payload: &SessionCommandPayload) -> bool {
        Self::command_has_worker_work(payload) || matches!(payload, SessionCommandPayload::AutoMessage { .. })
    }

    fn is_host(&self, chat_id: &str) -> bool {
        self.workspace().is_none_or(|ws| ws.is_host(chat_id))
    }

    /// Chat-config harness when the workspace row carries one, else the default.
    pub(crate) fn harness_for(&self, chat_id: &str) -> HarnessId {
        self.workspace()
            .and_then(|ws| ws.chat_config(chat_id))
            .map(|config| config.harness)
            .unwrap_or(self.inner.config.default_harness)
    }

    /// The harness a request dispatches on: the request's own pick when it
    /// carries one (rides the command plane, immune to registry-row races),
    /// else [`Self::harness_for`].
    pub(crate) fn harness_for_request(
        &self,
        chat_id: &str,
        request: &mast_proto::RunRequest,
    ) -> HarnessId {
        request.harness.unwrap_or_else(|| self.harness_for(chat_id))
    }

    /// Drain pending commands (host-only): evaluate → mark processed BEFORE execute →
    /// execute → write the outcome as the sole outcome writer.
    pub async fn drain_commands(&self, handle: &Arc<ChatDocHandle>) {
        self.drain_commands_inner(handle).await;
        self.kick_forward_waiters(handle);
    }

    /// Once `handle`'s chat has no pending command, drain the predecessors whose
    /// queue forward waited for it (see `forward_waiters`).
    fn kick_forward_waiters(&self, handle: &ChatDocHandle) {
        if self.test_hook("drop_forward_kick", &handle.chat_id) {
            return;
        }
        if !lock(&self.inner.forward_waiters).contains_key(&handle.chat_id)
            || handle.doc.read_commands().map_or(true, |commands| {
                commands.iter().any(|command| command.status == SessionCommandStatus::Pending)
            })
        {
            return;
        }
        let waiting = lock(&self.inner.forward_waiters).remove(&handle.chat_id).unwrap_or_default();
        for chat in waiting {
            self.forward_handed_off_queue_soon(&chat);
        }
    }

    async fn drain_commands_inner(&self, handle: &Arc<ChatDocHandle>) {
        let Some(sessions) = self.sessions() else {
            return; // executor not wired yet (or retired); the set_sessions kick re-drains
        };
        // Test seam: observe every pass, and let a test hold the drain.
        self.test_hook("drain_commands", &handle.chat_id);
        if self.test_hook("hold_command_drain", &handle.chat_id) {
            return;
        }
        if !self.is_host(&handle.chat_id) {
            return;
        }
        // A hand-off's successor waits for the predecessor to be confirmed
        // stopped; releasing the wait runs this drain again.
        if self.first_turn_held(&handle.chat_id) {
            return;
        }
        // Entries this pass decided to leave alone (processed dedupe hits).
        let mut skipped: HashSet<String> = HashSet::new();
        let mut quota_blocks_delivery = false;
        loop {
            let commands = match handle.doc.read_commands() {
                Ok(commands) => commands,
                Err(err) => {
                    tracing::warn!(chat = %handle.chat_id, error = %err, "command read failed");
                    return;
                }
            };
            // Each pass, after the read: a drain already running when a test
            // holds the chat must not run a command queued after the hold.
            if self.test_hook("hold_command_drain", &handle.chat_id) {
                return;
            }
            if commands.iter().any(Self::pending_worker_command) {
                self.restore_final_archived_worker(&handle.chat_id);
            }
            let is_processed = |id: &str| self.inner.store.is_processed(id).unwrap_or(false);
            // Dead-command sweep: Pending in the doc, consumed by the ledger,
            // and NOT mid-execution in this process — the crash window
            // between mark-processed and the outcome write. Left alone it is
            // a send no drain or retry can ever reach ("Sending…" forever,
            // 2026-08-19); terminalize it so the truth lands in the doc and
            // a user retry can mint a fresh attempt.
            for c in &commands {
                if c.status == SessionCommandStatus::Pending
                    && !skipped.contains(&c.id)
                    && is_processed(&c.id)
                    && !lock(&self.inner.executing).contains(&c.id)
                {
                    // `commands` may predate a racing drain that has since resolved
                    // this command (it writes the outcome before leaving `executing`),
                    // so the current row decides; a finished command is never
                    // overwritten.
                    let still_pending = handle.doc.read_commands().is_ok_and(|now| {
                        now.iter().any(|n| n.id == c.id && n.status == SessionCommandStatus::Pending)
                    });
                    if !still_pending {
                        continue;
                    }
                    tracing::warn!(chat = %handle.chat_id, command = %c.id,
                        "command consumed but never resolved (crash mid-execute?); rejecting");
                    self.resolve_command(
                        handle,
                        &c.id,
                        SessionCommandStatus::Rejected,
                        Some("interrupted before completion — retry to send again"),
                    );
                    skipped.insert(c.id.clone());
                }
            }
            // A provisional Manager chat runs only its own launch's command. A
            // message that reached its doc another way (sync from a peer) is
            // rejected here, so it cannot run once the chat is adopted.
            if let Some((launch_command, launch_message)) =
                self.provisional_launch_ids(&handle.chat_id)
            {
                for c in &commands {
                    let message_id = match &c.payload {
                        SessionCommandPayload::Run { message_id, .. }
                        | SessionCommandPayload::RunWithInstructions { message_id, .. } => {
                            Some(message_id.as_str())
                        }
                        SessionCommandPayload::Steer { message_id, .. } => message_id.as_deref(),
                        _ => continue,
                    };
                    // The launch's command, or a retry's re-issue of its message.
                    let own = c.id == launch_command || message_id == Some(launch_message.as_str());
                    if c.status == SessionCommandStatus::Pending
                        && !own
                        && !skipped.contains(&c.id)
                    {
                        self.resolve_command(
                            handle,
                            &c.id,
                            SessionCommandStatus::Rejected,
                            Some(Self::UNAUTHORIZED_FIRST_MESSAGE),
                        );
                        skipped.insert(c.id.clone());
                    }
                }
            }
            // An Assistant's first command waits for role activation and the
            // device-local designation. Manager launch semantics are unchanged.
            if self.workspace().and_then(|workspace| workspace.chat(&handle.chat_id).ok().flatten())
                .is_some_and(|chat| chat.standing_role_provisional_scope(mast_proto::StandingRoleKind::Assistant).is_some())
                || sessions.agent_tokens().pending_handoffs.blocks_assistant_successor(&handle.chat_id)
            {
                return;
            }
            // Worker work issued before an explicit archive waits, pending
            // and with no quota hold, until the chat is un-archived; the
            // un-archive drains it. Work issued after the archive (a peer's
            // send) revives the chat as a send does, and the earlier work
            // then runs in order.
            let paused_before = self.explicit_archive_time(&handle.chat_id).filter(|archived_at| {
                !commands.iter().any(|c| Self::pending_worker_command(c) && c.issued_at >= *archived_at)
            });
            let paused = |c: &SessionCommandEntry| {
                paused_before.is_some_and(|archived_at| {
                    Self::command_has_worker_work(&c.payload) && c.issued_at < archived_at
                })
            };
            let Some(entry) = commands
                .iter()
                .find(|c| {
                    c.status == SessionCommandStatus::Pending
                        && !skipped.contains(&c.id)
                        && !is_processed(&c.id)
                        && !paused(c)
                        && (!quota_blocks_delivery || matches!(
                            c.payload,
                            SessionCommandPayload::Interrupt {} | SessionCommandPayload::RespondLiveInput { .. }
                        ))
                })
                .cloned()
            else {
                return;
            };
            let messages = handle.doc.read_entries().unwrap_or_default();
            let current_turn_id = messages.iter().rev()
                .find(|message| !message.id.starts_with("provider-quota-hold:"))
                .map(|message| message.id.clone());
            let turn_is_past = |turn_id: &str| messages.iter().any(|m| m.id == turn_id);
            let mut disposition = evaluate_command(
                &entry,
                &EvaluationContext {
                    is_processed: &is_processed,
                    now_ms: now_ms(),
                    entries: &commands,
                    current_turn_id: current_turn_id.as_deref(),
                    turn_is_past: &turn_is_past,
                },
            );
            if disposition == CommandDisposition::Expired && sessions.has_turn_quota() {
                match self.inner.store.quota_attempt_state(&entry.id) {
                    Ok(Some(mast_sync::QuotaAttemptState::Held)) => disposition = CommandDisposition::Execute,
                    Ok(_) => {}
                    Err(error) => {
                        tracing::warn!(%error, "could not read quota hold state");
                        return;
                    }
                }
            }
            // Queued-attachment gate (BEFORE the processed mark — a deferred
            // command must stay eligible): a Run/Steer naming `pending://`
            // refs whose bytes haven't landed on this device yet waits for
            // the transfer instead of running without its images. The wait is
            // bounded; past it the command fails loudly.
            if matches!(disposition, CommandDisposition::Execute) {
                let missing = self.missing_attachments(&entry);
                if !missing.is_empty() {
                    if now_ms().saturating_sub(entry.issued_at) < ATTACHMENT_WAIT_MAX_MS {
                        tracing::info!(chat = %handle.chat_id, command = %entry.id,
                            missing = missing.len(), "command deferred: attachment bytes in transit");
                        self.arm_attachment_wait(handle);
                        return; // preserve order; UploadCommit / the wait timer re-kick
                    }
                    if let Err(err) = self.inner.store.mark_processed(&entry.id) {
                        tracing::error!(chat = %handle.chat_id, error = %err,
                            "processed-ledger write failed; halting drain");
                        return;
                    }
                    tracing::warn!(chat = %handle.chat_id, command = %entry.id,
                        "command rejected: attachments never arrived");
                    self.resolve_command(
                        handle,
                        &entry.id,
                        SessionCommandStatus::Rejected,
                        Some("attachments never arrived"),
                    );
                    continue;
                }
            }
            // Pinned-revision gate (BEFORE the processed mark, like the
            // attachment gate): an instruction-bearing Run whose exact
            // revision has not synced to this device waits, bounded from the
            // first deferral, then fails loudly. Never substituted.
            if matches!(disposition, CommandDisposition::Execute)
                && let SessionCommandPayload::RunWithInstructions { instructions, .. } =
                    &entry.payload
                && instruction_delivery::resolve_pin(
                    self.instruction_registry().as_deref(),
                    instructions,
                ) == PinResolution::Missing
            {
                let waited = {
                    let mut started = lock(&self.inner.revision_wait_started);
                    started
                        .entry(entry.id.clone())
                        .or_insert_with(std::time::Instant::now)
                        .elapsed()
                };
                if waited < self.revision_wait().max {
                    tracing::info!(chat = %handle.chat_id, command = %entry.id,
                        revision = %instructions.revision_id,
                        "command deferred: instruction revision not synced yet");
                    self.arm_revision_wait(handle);
                    return; // preserve order; the wait timer re-kicks
                }
                lock(&self.inner.revision_wait_started).remove(&entry.id);
                if let Err(err) = self.inner.store.mark_processed(&entry.id) {
                    tracing::error!(chat = %handle.chat_id, error = %err,
                        "processed-ledger write failed; halting drain");
                    return;
                }
                tracing::warn!(chat = %handle.chat_id, command = %entry.id,
                    "command rejected: instruction revision never synced");
                self.resolve_command(
                    handle,
                    &entry.id,
                    SessionCommandStatus::Rejected,
                    Some(&instruction_delivery::missing_revision_error(instructions)),
                );
                continue;
            }
            lock(&self.inner.revision_wait_started).remove(&entry.id);
            let _dispatch = if matches!(disposition, CommandDisposition::Execute)
                && Self::command_claims_dispatch(&entry.payload)
            {
                let Some(reservation) = sessions.reserve_dispatch(&handle.chat_id).await else { return; };
                Some(reservation)
            } else { None };
            let submitted_through_quota = sessions.has_turn_quota()
                && disposition == CommandDisposition::Execute
                && Self::is_quota_gated(&entry.payload);
            // In-flight claim: guards the dead-command sweep (an id in
            // `executing` is alive, not crashed) and serializes racing
            // drains on the same entry.
            if !lock(&self.inner.executing).insert(entry.id.clone()) {
                if submitted_through_quota {
                    return;
                }
                skipped.insert(entry.id.clone());
                continue;
            }
            // A drain that listed this command before another consumed it must
            // not run it again.
            if self.inner.store.is_processed(&entry.id).unwrap_or(false) {
                lock(&self.inner.executing).remove(&entry.id);
                continue;
            }
            // Test seam: reject this command as a start that failed would.
            if self.test_hook("reject_command", &handle.chat_id) {
                if let Err(err) = self.inner.store.mark_processed(&entry.id) {
                    tracing::error!(chat = %handle.chat_id, error = %err,
                        "processed-ledger write failed; halting drain");
                    lock(&self.inner.executing).remove(&entry.id);
                    return;
                }
                self.resolve_command(handle, &entry.id, SessionCommandStatus::Rejected, Some("injected rejection"));
                lock(&self.inner.executing).remove(&entry.id);
                continue;
            }
            // Test seam: a command is about to execute (its turn starts after this).
            self.test_hook("command_execute", &handle.chat_id);
            // Mark BEFORE executing: a crash mid-execution must never double-run a
            // command whose side effect may already have happened.
            if !submitted_through_quota && let Err(err) = self.inner.store.mark_processed(&entry.id) {
                tracing::error!(chat = %handle.chat_id, error = %err, "processed-ledger write failed; halting drain");
                lock(&self.inner.executing).remove(&entry.id);
                return;
            }
            match disposition {
                CommandDisposition::Skip => {
                    skipped.insert(entry.id.clone());
                }
                CommandDisposition::Expired => {
                    self.resolve_command(handle, &entry.id, SessionCommandStatus::Expired, None);
                }
                CommandDisposition::Superseded => {
                    self.resolve_command(handle, &entry.id, SessionCommandStatus::Superseded, None);
                }
                CommandDisposition::Execute => {
                    let delivery = self.execute(&sessions, handle, &entry);
                    let outcome = if submitted_through_quota {
                        crate::quota_admission::DELIVERY_COMMAND.scope(entry.id.clone(), delivery).await
                    } else {
                        delivery.await
                    };
                    if submitted_through_quota && matches!(outcome, Err(EngineError::QuotaHeld(_) | EngineError::ProviderTurnBusy)) {
                        // The receipt is durable, and the command keeps its id,
                        // queue position and owner. Only safe controls can pass it.
                        if let Err(EngineError::QuotaHeld(reason)) = &outcome {
                            handle.note_quota_hold(&entry.id, reason);
                        }
                        lock(&self.inner.executing).remove(&entry.id);
                        skipped.insert(entry.id);
                        quota_blocks_delivery = true;
                        continue;
                    }
                    if submitted_through_quota && let Err(err) = self.inner.store.mark_processed(&entry.id) {
                        tracing::error!(chat = %handle.chat_id, error = %err, "processed-ledger write failed; halting drain");
                        lock(&self.inner.executing).remove(&entry.id);
                        return;
                    }
                    let (status, resolution) = match outcome {
                        Ok(outcome) => outcome,
                        Err(EngineError::QuotaAlreadyClaimed) => (SessionCommandStatus::Applied, None),
                        Err(err) => self.reject_command(handle, &entry.id, err),
                    };
                    self.resolve_command(handle, &entry.id, status, resolution.as_deref());
                }
            }
            lock(&self.inner.executing).remove(&entry.id);
        }
    }

    /// The command's `pending://` attachment refs whose bytes are NOT on this
    /// device's disk yet. Empty when the command names none, when everything
    /// has landed, or when no uploads store is wired (tests) — absence of the
    /// subsystem must never wedge a queue.
    fn missing_attachments(&self, entry: &SessionCommandEntry) -> Vec<String> {
        let refs: Vec<String> = match &entry.payload {
            SessionCommandPayload::Run { request, .. }
            | SessionCommandPayload::RunWithInstructions { request, .. }
            | SessionCommandPayload::AutoMessage { request, .. }
            | SessionCommandPayload::RetryProviderTurn { request, .. } => request
                .attachments
                .iter()
                .filter(|p| crate::uploads::is_pending_ref(p))
                .cloned()
                .collect(),
            SessionCommandPayload::Steer { prompt, .. } => crate::uploads::pending_refs_in(prompt),
            _ => Vec::new(),
        };
        if refs.is_empty() {
            return refs;
        }
        let Some(uploads) = self.inner.uploads.get() else {
            return Vec::new();
        };
        refs.into_iter()
            .filter(|r| uploads.resolve_pending(r).is_none())
            .collect()
    }

    /// Arm (once per chat) the deferred-command re-check loop: while a
    /// pending unprocessed command still waits on attachment bytes, re-drain
    /// on a cadence so the bounded wait actually expires even if every
    /// event-driven kick was missed.
    fn arm_attachment_wait(&self, handle: &Arc<ChatDocHandle>) {
        let chat = handle.chat_id.clone();
        if !lock(&self.inner.drain_waiting).insert(chat.clone()) {
            return;
        }
        let weak = Arc::downgrade(handle);
        let host = self.clone();
        self.spawn_worker(async move {
            loop {
                tokio::time::sleep(ATTACHMENT_WAIT_RECHECK).await;
                let Some(handle) = weak.upgrade() else { break };
                if !host.awaiting_attachments(&handle) {
                    break;
                }
                host.drain_commands(&handle).await;
                let Some(handle) = weak.upgrade() else { break };
                if !host.awaiting_attachments(&handle) {
                    break;
                }
            }
            lock(&host.inner.drain_waiting).remove(&chat);
        });
    }

    /// Arm (once per chat) the re-drain loop for commands deferred on a
    /// pinned instruction revision that has not synced yet: backoff steps
    /// until it lands or the bounded wait expires (the drain then rejects).
    fn arm_revision_wait(&self, handle: &Arc<ChatDocHandle>) {
        let key = format!("revision:{}", handle.chat_id);
        if !lock(&self.inner.drain_waiting).insert(key.clone()) {
            return;
        }
        let weak = Arc::downgrade(handle);
        let host = self.clone();
        self.spawn_worker(async move {
            let mut attempt = 0u32;
            loop {
                tokio::time::sleep(host.revision_wait().step(attempt)).await;
                attempt = attempt.saturating_add(1);
                let Some(handle) = weak.upgrade() else { break };
                // Drain first: a revision that just landed is the reason to
                // stop waiting, and its command still has to run.
                host.drain_commands(&handle).await;
                if !host.awaiting_revisions(&handle) {
                    break;
                }
            }
            lock(&host.inner.drain_waiting).remove(&key);
        });
    }

    /// True while some pending, unprocessed command waits on its revision.
    fn awaiting_revisions(&self, handle: &Arc<ChatDocHandle>) -> bool {
        let registry = self.instruction_registry();
        handle
            .doc
            .read_commands()
            .unwrap_or_default()
            .iter()
            .any(|c| {
                c.status == SessionCommandStatus::Pending
                    && !self.inner.store.is_processed(&c.id).unwrap_or(false)
                    && matches!(
                        &c.payload,
                        SessionCommandPayload::RunWithInstructions { instructions, .. }
                            if instruction_delivery::resolve_pin(registry.as_deref(), instructions)
                                == PinResolution::Missing
                    )
            })
    }

    /// True while some pending, unprocessed command still waits on bytes.
    fn awaiting_attachments(&self, handle: &Arc<ChatDocHandle>) -> bool {
        let commands = handle.doc.read_commands().unwrap_or_default();
        commands.iter().any(|c| {
            c.status == SessionCommandStatus::Pending
                && !self.inner.store.is_processed(&c.id).unwrap_or(false)
                && !self.missing_attachments(c).is_empty()
        })
    }

    /// Rewrite a request's landed `pending://` refs to this device's absolute
    /// paths — in the attachments list AND the prompt text — so the harness
    /// (and the persisted user entry) see ordinary local files, exactly like
    /// the legacy pre-upload flow produced.
    fn resolve_request_attachments(&self, request: &mut mast_proto::RunRequest) {
        let Some(uploads) = self.inner.uploads.get() else {
            return;
        };
        for path in request.attachments.iter_mut() {
            if let Some(abs) = uploads.resolve_pending(path) {
                request.prompt = request.prompt.replace(path.as_str(), &abs);
                *path = abs;
            }
        }
    }

    /// [`Self::resolve_request_attachments`] for a bare prompt (Steer).
    fn resolve_prompt_attachments(&self, prompt: &str) -> String {
        let Some(uploads) = self.inner.uploads.get() else {
            return prompt.to_string();
        };
        let mut out = prompt.to_string();
        for r in crate::uploads::pending_refs_in(prompt) {
            if let Some(abs) = uploads.resolve_pending(&r) {
                out = out.replace(&r, &abs);
            }
        }
        out
    }

    /// Resolution for a command that failed with `err`. A typed
    /// instruction-delivery refusal resolves with its message and records the
    /// typed outcome on the command row (`outcome` key), which is what makes
    /// it actionable for clients (WatchQueue `rejectedSends`).
    fn reject_command(
        &self,
        handle: &ChatDocHandle,
        command_id: &str,
        err: EngineError,
    ) -> (SessionCommandStatus, Option<String>) {
        match err {
            EngineError::InstructionDelivery(rejection) => {
                // A relayed entry may not be in this doc yet; its outcome
                // then travels only in the relay reply.
                if let Err(err) = handle
                    .doc
                    .set_command_outcome(command_id, &rejection.outcome)
                {
                    tracing::debug!(chat = %handle.chat_id, command = %command_id, error = %err,
                        "command outcome not recorded");
                }
                (SessionCommandStatus::Rejected, Some(rejection.message))
            }
            other => (SessionCommandStatus::Rejected, Some(other.to_string())),
        }
    }

    /// Host-only outcome write (ledger rule 2).
    pub(crate) fn resolve_command(
        &self,
        handle: &ChatDocHandle,
        command_id: &str,
        status: SessionCommandStatus,
        resolution: Option<&str>,
    ) {
        if let Err(err) = handle
            .doc
            .set_command_status(command_id, status, resolution)
        {
            tracing::warn!(
                chat = %handle.chat_id,
                command = %command_id,
                error = %err,
                "command outcome write failed"
            );
        }
        self.discard_quota_hold(command_id);
    }

    async fn execute(
        &self,
        sessions: &SessionsEngine,
        handle: &Arc<ChatDocHandle>,
        entry: &SessionCommandEntry,
    ) -> Result<(SessionCommandStatus, Option<String>), EngineError> {
        let chat_id = &handle.chat_id;
        // A command another chat sent, or an automatic message, is agent-led
        // whatever origin its request claims.
        let agent_led = agent_led_entry(entry);
        let entry = agent_led.as_deref().unwrap_or(entry);
        let _delivery = if matches!(&entry.payload,
            SessionCommandPayload::Run { .. } | SessionCommandPayload::RunWithInstructions { .. }
            | SessionCommandPayload::Steer { .. } | SessionCommandPayload::AutoMessage { .. }
            | SessionCommandPayload::RespondInput { .. } | SessionCommandPayload::RespondLiveInput { .. }
            | SessionCommandPayload::RetryProviderTurn { .. }) {
            Some(handle.delivery_lock.lock().await)
        } else { None };
        if matches!(
                &entry.payload,
                SessionCommandPayload::Run { request, .. }
                    | SessionCommandPayload::RunWithInstructions { request, .. }
                    if request.prompt.starts_with("[Mast system message, not from the user: coordinator hand-off.]")
            )
            && sessions.agent_tokens().manager_status().test_hook("automatic_handoff_turn_reject", chat_id)
        {
            return Ok((SessionCommandStatus::Rejected, Some("injected first turn rejection".into())));
        }
        if matches!(
            &entry.payload,
            SessionCommandPayload::Run { .. }
                | SessionCommandPayload::RunWithInstructions { .. }
                | SessionCommandPayload::Steer { .. }
                | SessionCommandPayload::AutoMessage { .. }
        ) {
            self.yield_event_turn_to_user(chat_id).await;
        }
        match &entry.payload {
            SessionCommandPayload::Run {
                request,
                message_id,
            } => {
                let folded = self.claim_foldable_rows(handle, entry);
                let delivered = self
                    .execute_run_folded(sessions, handle, entry, request.clone(), message_id, None, None, &folded)
                    .await;
                self.settle_folded_rows(handle, folded, &delivered, entry);
                delivered
            }
            SessionCommandPayload::RetryProviderTurn {
                request, message_id, error_entry_id, force_fresh,
            } => {
                if entry.issued_by != self.inner.config.device_id {
                    return Ok((SessionCommandStatus::Rejected, Some("The hosting device changed before the retry ran".into())));
                }
                let harness = self.harness_for_request(chat_id, request);
                let mut request = request.clone();
                self.resolve_request_attachments(&mut request);
                if let Some(error_entry_id) = error_entry_id {
                    self.dispatch_retry_with_source_context(
                        sessions, chat_id, harness, request, message_id.clone(), error_entry_id.clone(),
                    ).await?;
                } else {
                    self.restrict_manager_request(chat_id, &mut request);
                    if let Some(validated) = self.validate_bound_dispatch(chat_id).await? {
                        pin_bound_request(chat_id, &validated, &mut request)?;
                    }
                    self.stamp_dispatch_source(chat_id, &request).await;
                    sessions.dispatch_provider_startup_retry(
                        chat_id, harness, request, message_id.clone(), *force_fresh,
                    ).await?;
                }
                Ok((SessionCommandStatus::Applied, None))
            }
            SessionCommandPayload::RunWithInstructions {
                request,
                message_id,
                instructions,
                context_reset_confirmed,
            } => {
                let folded = self.claim_foldable_rows(handle, entry);
                let delivered = self
                    .execute_run_folded(
                        sessions,
                        handle,
                        entry,
                        request.clone(),
                        message_id,
                        Some((instructions, *context_reset_confirmed)),
                        None,
                        &folded,
                    )
                    .await;
                self.settle_folded_rows(handle, folded, &delivered, entry);
                delivered
            }
            SessionCommandPayload::Steer { prompt, message_id } => {
                let folded = self.claim_foldable_rows(handle, entry);
                let delivered = self
                    .deliver_prompt_folded(
                        sessions,
                        handle,
                        &entry.id,
                        prompt,
                        message_id.clone(),
                        entry.issued_at,
                        &folded,
                    )
                    .await;
                self.settle_folded_rows(handle, folded, &delivered, entry);
                delivered
            }
            SessionCommandPayload::AutoMessage { request, message_id, instructions } => {
                let folded = self.claim_foldable_rows(handle, entry);
                let delivered = self
                    .deliver_auto_message(sessions, handle, entry, request, message_id, instructions.as_ref(), &folded)
                    .await;
                self.settle_folded_rows(handle, folded, &delivered, entry);
                delivered
            }
            SessionCommandPayload::Interrupt {} => {
                self.interrupt_and_pause_queue(sessions, handle).await?;
                self.stop_quota_holds(sessions, handle).await;
                Ok((SessionCommandStatus::Applied, None))
            }
            SessionCommandPayload::ConfirmInstructionContextReset {
                queued_message_id,
                revision_id,
            } => {
                self.confirm_queued_context_reset(handle, queued_message_id, revision_id)
                    .await
            }
            SessionCommandPayload::KeepQueuedInstructionSession { queued_message_id } => {
                self.keep_queued_instruction_session(handle, queued_message_id)
                    .await
            }
            SessionCommandPayload::RespondLiveInput { request_id, answers } => {
                match sessions.respond_live_input(chat_id, request_id, answers.clone()) {
                    Ok(true) => Ok((SessionCommandStatus::Applied, None)),
                    Ok(false) => Ok((SessionCommandStatus::Rejected, Some("This request is no longer live".into()))),
                    Err(error) => Ok((SessionCommandStatus::Rejected, Some(error.to_string()))),
                }
            }
            SessionCommandPayload::RespondInput {
                request_id,
                answers,
                origin: answered_by,
            } => {
                // Approval protocols accept option labels only. A custom reply is
                // a new instruction, not a malformed verdict. Interrupt first so
                // the pending operation cannot run ahead of the user's correction.
                let open_questions = handle.doc.read_entries()?.iter().rev().find_map(|entry| {
                    entry.parts.iter().find_map(|part| match part {
                        MessagePart::Input { request_id: id, questions, resolved: false, .. }
                            if id == request_id => Some(questions.clone()),
                        _ => None,
                    })
                });
                let current_request = !sessions.turn_in_flight(chat_id)
                    || sessions.has_pending_input(chat_id, request_id);
                if current_request
                    && let Some(prompt) = open_questions.as_deref()
                        .and_then(|questions| approval_reply_prompt(questions, answers))
                {
                    self.interrupt_and_pause_queue(sessions, handle).await?;
                    let delivered = self.deliver_prompt(
                        sessions, handle, &entry.id, &prompt,
                        Some(format!("{}-reply", entry.id)), entry.issued_at,
                    ).await?;
                    handle.doc.resolve_input(request_id)?;
                    return Ok(delivered);
                }
                if sessions.has_turn_quota() && sessions.has_pending_input(chat_id, request_id) {
                    self.mark_gated_processed(&entry.id)?;
                }
                if sessions.respond_input(chat_id, request_id, answers.clone())? {
                    return Ok((SessionCommandStatus::Applied, None));
                }
                if answers.iter().any(|a| a.labels.iter().any(|l| mast_proto::is_always_allow_label(l))) {
                    return Ok((SessionCommandStatus::Rejected, Some("This request is no longer live, so no rule was saved. Add it to ~/.mast/settings.json, or wait for the agent to ask again.".into())));
                }
                // No live resolver. Only a request id the doc shows as an
                // OPEN question on a SETTLED entry gets the orphan fallback:
                // a mismatched or already-resolved id is a stale/buggy answer
                // and must still reject, and a still-streaming entry's
                // question belongs to the live run (a just-consumed resolver
                // racing a second answer must not spawn a duplicate turn).
                let questions = handle.doc.read_entries().ok().and_then(|entries| {
                    entries
                        .iter()
                        .rev()
                        .filter(|e| e.status != Some(MessageStatus::Streaming))
                        .find_map(|e| {
                            e.parts.iter().find_map(|p| match p {
                                MessagePart::Input {
                                    request_id: rid,
                                    questions,
                                    resolved: false,
                                    ..
                                } if rid == request_id => Some(questions.clone()),
                                _ => None,
                            })
                        })
                });
                let Some(questions) = questions else {
                    return Ok((
                        SessionCommandStatus::Rejected,
                        Some("no pending input request".into()),
                    ));
                };
                let mut validated_answers = answers.clone();
                if let Err(error) = mast_proto::validate_input_answers(&questions, &mut validated_answers) {
                    return Ok((SessionCommandStatus::Rejected, Some(error)));
                }
                // The run died under the question (engine restart, crash).
                // The question is still open in the doc and the command is
                // durable, so honor it anyway — stamp the part resolved and
                // deliver the answers as the next (resumed) turn, the same
                // fallback a dead-run steer takes. The question UI stays up
                // until the user answers (user requirement); this is what
                // makes that answer still WORK.
                let request = sessions
                    .last_request(chat_id)
                    .or_else(|| self.request_from_chat_row(chat_id, ""));
                let Some(mut request) = request else {
                    return Ok((
                        SessionCommandStatus::Rejected,
                        Some("no pending input request and no prior run config".into()),
                    ));
                };
                request.prompt = respond_input_prompt(&questions, &validated_answers);
                // Whoever answered owns the new turn: the user's answer from the
                // question UI is never held; an agent's answer (or one another
                // chat sent) stays under the caps.
                request.origin = if entry.source_chat_id.is_some() {
                    mast_proto::TurnOrigin::Agent
                } else {
                    *answered_by
                };
                request.resume = None; // dispatch re-derives the harness session
                request.attachments = Vec::new();
                self.apply_chat_approval(chat_id, &mut request);
                self.follow_manager_setting(chat_id, &mut request);
                let harness = self.harness_for_request(chat_id, &request);
                self.dispatch_with_source_context(
                    sessions, chat_id, harness, request, Some(format!("{}-reply", entry.id)),
                ).await?;
                if let Err(err) = handle.doc.resolve_input(request_id) {
                    tracing::warn!(chat = %chat_id, request = %request_id, error = %err,
                        "orphaned input resolve failed");
                }
                Ok((
                    SessionCommandStatus::Applied,
                    Some("answered as new turn".into()),
                ))
            }
        }
    }

    /// Whether the device hosting `chat_id` reads envelope version 2: this
    /// device, or a peer that advertises `directive-ledger-v1`. An unknown
    /// peer does not.
    fn host_reads_directive_envelope(&self, chat_id: &str) -> bool {
        let Some(host_id) = self.remote_host_for(chat_id) else { return true };
        self.workspace()
            .and_then(|workspace| workspace.read_devices().ok())
            .is_some_and(|devices| {
                devices
                    .iter()
                    .find(|device| device.id == host_id)
                    .is_some_and(|device| device.supports(mast_proto::capabilities::DIRECTIVE_LEDGER_V1))
            })
    }

    /// Whether message `id` is already queued, a command or a transcript
    /// entry of the chat: the durable record that a directive update was
    /// delivered by message.
    // EngineError is large because of its instruction-delivery variant, as for the rest of this file.
    #[allow(clippy::result_large_err)]
    pub(crate) fn message_id_seen(&self, chat_id: &str, id: &str) -> Result<bool, EngineError> {
        let handle = self.open(chat_id)?;
        if handle.doc.has_queued_id(id) {
            return Ok(true);
        }
        if handle.doc.read_commands().is_ok_and(|commands| commands.iter().any(|command| command.id == id)) {
            return Ok(true);
        }
        Ok(handle.doc.read_entries().is_ok_and(|entries| entries.iter().any(|entry| entry.id == id)))
    }

    /// Live delivery of a changed directive list (IS-T2, design §7.3). When the
    /// chat's selected revision carries an older directive delivery key, a
    /// new revision is made from the selected one (so instruction edits made
    /// since stay unapplied drift) and applied at this message's turn
    /// boundary: Claude replaces it in place. A harness that cannot replace in
    /// place (Codex, Cursor) or a host that does not read version 2 gets a
    /// system message instead of a forced context reset; its derived id makes
    /// a repeat a no-op. `Ok(None)` when nothing changed.
    // EngineError is large because of its instruction-delivery variant, as for the rest of this file.
    #[allow(clippy::result_large_err)]
    fn refresh_directive_revision(
        &self,
        chat_id: &str,
        message_id: &str,
    ) -> Result<Option<InstructionRevisionPin>, EngineError> {
        use mast_doc::work_outline::instructions::DirectiveRefresh;
        use mast_proto::{
            ApplyInstructionRevisionParams, CreateInstructionRevisionParams,
            InstructionApplicationReason, InstructionTurnBoundary, WorkOutlineActor,
            WorkOutlineActorKind, WorkOutlineMutation, derive_id, roles,
        };
        let Some(workspace) = self.workspace() else { return Ok(None) };
        if crate::work_outline::writes_disabled() {
            return Ok(None);
        }
        let DirectiveRefresh::Needed { work_item_id, base_revision_id, role, to_delivery_key, .. } =
            workspace.directive_refresh(chat_id, now_ms())
        else {
            return Ok(None);
        };
        // What the chat was last told is the revision it has now: a message lists
        // the retirements since then.
        let since_ms = workspace.instruction_revision(&base_revision_id).map(|revision| revision.created_at);
        let key = to_delivery_key.clone().unwrap_or_default();
        let harness = self.harness_for(chat_id);
        // Tell David when the list is too long to show in full.
        if let Some(space) = workspace.chat(chat_id)?.and_then(|chat| chat.space_id) {
            crate::directives::render::note_overflow(workspace, &space, &work_item_id, now_ms());
        }
        let delivery = directive_delivery(
            self.host_reads_directive_envelope(chat_id),
            harness,
            mast_harness::declared_replace_strategy(harness),
        );
        if delivery == DirectiveDelivery::Message {
            self.queue_directive_update_message(chat_id, &work_item_id, &key, since_ms)?;
            return Ok(None);
        }
        self.preflight_instruction_host(chat_id, harness)?;
        let actor = WorkOutlineActor {
            kind: WorkOutlineActorKind::User,
            device_id: self.inner.config.device_id.clone(),
            chat_id: None,
            message_id: None,
        };
        // The revision's inputs include its base and role, so the operation id
        // does too: a refresh built on another base is a new revision.
        let revision_op = derive_id(
            &format!("directive refresh {chat_id} {base_revision_id} {role:?} {key}"),
            roles::REVISION,
        );
        let apply_op = derive_id(&format!("directive refresh apply {chat_id} {key} {message_id}"), roles::APPLICATION);
        let revision_id = workspace
            .work_outline_mutate(
                &WorkOutlineMutation::CreateInstructionRevision(CreateInstructionRevisionParams {
                    work_item_id,
                    operation_id: revision_op,
                    role,
                    base_revision_id: Some(base_revision_id),
                    directives: true,
                }),
                &actor,
                &[],
            )
            .and_then(|reply| reply.into_revision_id())
            .map_err(|error| EngineError::Other(format!("Could not update directives: {}", error.message)))?;
        workspace
            .work_outline_mutate(
                &WorkOutlineMutation::ApplyInstructionRevision(ApplyInstructionRevisionParams {
                    chat_id: chat_id.to_owned(),
                    revision_id: revision_id.clone(),
                    reason: InstructionApplicationReason::Explicit,
                    turn_boundary: Some(InstructionTurnBoundary { message_id: Some(message_id.to_owned()) }),
                    operation_id: apply_op,
                }),
                &actor,
                &[],
            )
            .map_err(|error| EngineError::Other(format!("Could not update directives: {}", error.message)))?;
        let revision = workspace.instruction_revision(&revision_id).ok_or_else(|| {
            EngineError::Other("The directive instruction revision is unavailable".into())
        })?;
        Ok(Some(InstructionRevisionPin { revision_id, revision_hash: revision.body.hash }))
    }

    /// Queue the directive update message as the live refresh would for a
    /// chat that cannot take a revision in place. For tests of the message
    /// path, which needs a harness that is not the in-place mock.
    #[doc(hidden)]
    // EngineError is large because of its instruction-delivery variant, as for the rest of this file.
    #[allow(clippy::result_large_err)]
    pub fn queue_directive_update_for_test(
        &self,
        chat_id: &str,
        work_item_id: &str,
        key: &str,
    ) -> Result<(), EngineError> {
        self.queue_directive_update_message(chat_id, work_item_id, key, None)
    }

    /// Queue the "directive update" system message for a chat that cannot take
    /// the new revision in place. Once per chat and delivery key: a process
    /// remembers what it queued, and after a restart one durable check of the
    /// chat's queue, commands and transcript answers once. An empty set sends
    /// a message saying so, so the chat does not keep a stale list.
    // EngineError is large because of its instruction-delivery variant, as for the rest of this file.
    #[allow(clippy::result_large_err)]
    fn queue_directive_update_message(
        &self,
        chat_id: &str,
        work_item_id: &str,
        key: &str,
        since_ms: Option<i64>,
    ) -> Result<(), EngineError> {
        use std::collections::HashSet;
        use std::sync::{Mutex, OnceLock};
        static QUEUED: OnceLock<Mutex<HashSet<String>>> = OnceLock::new();
        let Some(workspace) = self.workspace() else { return Ok(()) };
        let key = if key.is_empty() { "empty" } else { key };
        let id = crate::directives::render::directive_update_message_id(chat_id, key);
        let queued = QUEUED.get_or_init(Default::default);
        if lock(queued).contains(&id) {
            return Ok(());
        }
        if self.message_id_seen(chat_id, &id)? {
            lock(queued).insert(id);
            return Ok(());
        }
        let Some(space) = workspace.chat(chat_id)?.and_then(|chat| chat.space_id) else { return Ok(()) };
        let text = match crate::directives::render::current_block_text(workspace, &space, work_item_id, now_ms()) {
            Some(block) => {
                let retirements = crate::directives::retirement_notice::for_scope(
                    workspace, &space, work_item_id, now_ms(), since_ms,
                );
                crate::directives::render::directive_update_message(&block, key, retirements.as_deref())
            }
            None => crate::directives::render::directive_cleared_message(),
        };
        self.queue_message_core(chat_id, &text, Vec::new(), true, false, Some(id.as_str()), None, mast_proto::TurnOrigin::Agent, false)?;
        lock(queued).insert(id);
        Ok(())
    }

    /// Add a Manager's role to a chat that predates it: the next plain send
    /// of a Manager chat whose selected revision lacks the role gets a new
    /// revision of that selection plus the role, applied at this message's
    /// turn boundary. It is built from the chat's own selected revision, so
    /// instructions edited since stay unapplied drift. The replacement then
    /// runs through the ordinary delivery path, which keeps a queued turn's
    /// own pin, resumes a Claude session and asks before a Codex context
    /// reset; a kept session is never asked again. Any failure leaves the
    /// send as it was.
    fn upgrade_manager_role(
        &self,
        sessions: &SessionsEngine,
        chat_id: &str,
        message_id: &str,
        harness: HarnessId,
    ) -> Result<Option<InstructionRevisionPin>, EngineError> {
        use mast_doc::work_outline::instructions::ManagerRoleUpgrade;
        use mast_proto::{
            ApplyInstructionRevisionParams, CreateInstructionRevisionParams,
            InstructionApplicationReason, InstructionTurnBoundary, WorkOutlineActor,
            WorkOutlineActorKind, WorkOutlineMutation, derive_id, roles,
        };
        let Some(workspace) = self.workspace() else { return Ok(None); };
        if sessions.turn_instruction_pin(chat_id, message_id).is_some() {
            return Ok(None);
        }
        let ManagerRoleUpgrade::Needed {
            work_item_id,
            base_revision_id,
        } = workspace.manager_role_upgrade(chat_id)
        else {
            return Ok(None);
        };
        if crate::work_outline::writes_disabled() {
            return Err(EngineError::Other("Cannot add Manager instructions while Work Outline writes are disabled".into()));
        }
        self.preflight_instruction_host(chat_id, harness)?;
        if workspace.manager_runs_read_only(chat_id) && !mast_harness::capabilities(harness).read_only {
            return Err(EngineError::Other(format!(
                "{harness:?} has no read-only mode, which a Manager needs; use Claude Code or Codex"
            )));
        }
        let actor = WorkOutlineActor {
            kind: WorkOutlineActorKind::User,
            device_id: self.inner.config.device_id.clone(),
            chat_id: None,
            message_id: None,
        };
        let base = base_revision_id.as_deref().unwrap_or("none");
        let base_revision_id = base_revision_id.clone();
        let revision_op = derive_id(&format!("manager role upgrade {chat_id} {base}"), roles::REVISION);
        let apply_op = derive_id(
            &format!("manager role apply {chat_id} {base} {message_id}"),
            roles::APPLICATION,
        );
        let upgraded = (|| {
            let revision_id = workspace
                .work_outline_mutate(
                    &WorkOutlineMutation::CreateInstructionRevision(CreateInstructionRevisionParams {
                        work_item_id,
                        operation_id: revision_op,
                        role: Some(mast_proto::StandingRoleKind::Manager),
                        // No selection stays empty: the project's newer text
                        // is unapplied drift, not part of this upgrade.
                        base_revision_id: Some(base_revision_id.unwrap_or_default()),
                        // Keeps the directive block the chat already has.
                        directives: self.host_reads_directive_envelope(chat_id),
                    }),
                    &actor,
                    &[],
                )
                .and_then(|reply| reply.into_revision_id())?;
            workspace.work_outline_mutate(
                &WorkOutlineMutation::ApplyInstructionRevision(ApplyInstructionRevisionParams {
                    chat_id: chat_id.to_owned(),
                    revision_id: revision_id.clone(),
                    reason: InstructionApplicationReason::Explicit,
                    turn_boundary: Some(InstructionTurnBoundary {
                        message_id: Some(message_id.to_owned()),
                    }),
                    operation_id: apply_op,
                }),
                &actor,
                &[],
            )?;
            Ok::<_, mast_proto::WorkOutlineError>(revision_id)
        })();
        let revision_id = upgraded.map_err(|error| EngineError::Other(format!(
            "Could not add Manager instructions: {}", error.message
        )))?;
        let revision = workspace.instruction_revision(&revision_id).ok_or_else(||
            EngineError::Other("The new Manager instruction revision is unavailable".into())
        )?;
        Ok(Some(InstructionRevisionPin { revision_id, revision_hash: revision.body.hash }))
    }

    /// Execute a Run (plain or instruction-bearing): attachments, worktree,
    /// claim, config backfill, canonical user message, dispatch. `pinned` is
    /// the command's instruction pin plus the context-reset confirmation.
    /// `fold` holds the queued notes claimed ahead of this one (the sender's
    /// own, and held notes): each lands in the transcript as its own user
    /// message, then this message, and the provider gets one prompt with the
    /// rows first.
    #[allow(clippy::too_many_arguments, clippy::ptr_arg)] // ptr_arg: the body clones message_id into an owned String
    async fn execute_run_folded(
        &self,
        sessions: &SessionsEngine,
        handle: &Arc<ChatDocHandle>,
        entry: &SessionCommandEntry,
        request: mast_proto::RunRequest,
        message_id: &String,
        pinned: Option<(&InstructionRevisionPin, bool)>,
        dispatch_guard: Option<&tokio::sync::OwnedMutexGuard<()>>,
        fold: &[QueuedMessage],
    ) -> Result<(SessionCommandStatus, Option<String>), EngineError> {
        let chat_id = &handle.chat_id;
        let mut request = request;
        // A sender never supplies the envelope; the host resolves it below.
        request.instructions = None;
        // What the sender asked for, before a Manager's setting restricts it:
        // a chat with no stored config is stamped with this, never with the
        // restriction, so turning the setting off can loosen it later.
        let mut requested_sandbox = request.sandbox;
        self.restrict_manager_request(chat_id, &mut request);
        // A Reviewer's or Verifier's narrowing is its role, not a setting
        // that can be turned off, so its backfilled config keeps it.
        if self.workspace().is_some_and(|ws| {
            ws.standing_role_of_chat(chat_id).is_some_and(|role| role.role.is_check_role())
        }) {
            requested_sandbox = request.sandbox;
        }
        // Queued-attachment refs (`pending://`) resolve to this
        // host's absolute paths before anything persists or
        // dispatches — the drain already gated on the bytes being
        // present, so every ref resolves here.
        self.resolve_request_attachments(&mut request);
        // Work Outline execution scope (contract 6.3): a bound Chat runs only
        // in its validated execution root, BEFORE any worktree is
        // materialized, any row is claimed, or the user message is written.
        // A failure rejects the command; it never falls back to another
        // directory. Unbound Chats are unaffected.
        match self.validate_bound_dispatch(chat_id).await {
            Ok(None) => {}
            Ok(Some(validated)) => {
                if let Err(err) = pin_bound_request(chat_id, &validated, &mut request) {
                    return Ok((SessionCommandStatus::Rejected, Some(err.to_string())));
                }
            }
            Err(err) => return Ok((SessionCommandStatus::Rejected, Some(err.to_string()))),
        }
        // Work Outline instructions (contract 5.3/5.5): resolve the pinned
        // revision, verify it, and check the harness BEFORE anything is
        // written. A plain Run that reaches the host (an older sender, or one
        // whose registry had not synced the selection) is still a NEW
        // user-authored message: it takes the Chat's selected revision over
        // the session's previous one (a replacement at the Turn boundary).
        // Only a re-execution of a message that already dispatched keeps its
        // own Turn pin.
        let upgrade_pin = match pinned {
            None => {
                let harness = self.harness_for_request(chat_id, &request);
                match self.upgrade_manager_role(sessions, chat_id, message_id, harness) {
                    Ok(pin) => pin,
                    Err(error) => return Ok((SessionCommandStatus::Rejected, Some(error.to_string()))),
                }
            }
            Some(_) => None,
        };
        let pinned = pinned.or(upgrade_pin.as_ref().map(|pin| (pin, false)));
        let pinned = match pinned {
            Some((pin, confirmed)) => {
                match instruction_delivery::resolve_pin(self.instruction_registry().as_deref(), pin)
                {
                    PinResolution::Ready(envelope) => Some((envelope, confirmed)),
                    PinResolution::Missing => {
                        return Ok((
                            SessionCommandStatus::Rejected,
                            Some(instruction_delivery::missing_revision_error(pin)),
                        ));
                    }
                    PinResolution::Failed(message) => {
                        return Ok((SessionCommandStatus::Rejected, Some(message)));
                    }
                }
            }
            None => match sessions
                .turn_instruction_pin(chat_id, message_id)
                .or_else(|| self.selected_instruction_revision(chat_id))
            {
                Some(pin) => match self.resolve_instruction_pin(&pin).await {
                    Ok(envelope) => Some((envelope, false)),
                    Err(err) => {
                        return Ok((SessionCommandStatus::Rejected, Some(err.to_string())));
                    }
                },
                None => None,
            },
        };
        if let Some((envelope, confirmed)) = &pinned {
            let harness = self.harness_for_request(chat_id, &request);
            let support = sessions.instruction_support(harness)?;
            if let Err(message) = instruction_delivery::check_support(harness, &support, envelope) {
                let mut rejection = instruction_delivery::local_harness_unsupported(
                    &self.inner.config.device_id,
                    harness,
                    "",
                    None,
                );
                rejection.message = message;
                return Ok(self.reject_command(
                    handle,
                    &entry.id,
                    EngineError::InstructionDelivery(Box::new(rejection)),
                ));
            }
            request.instructions = Some(InstructionDelivery {
                envelope: envelope.clone(),
                transition: InstructionTransition::Fresh,
            });
            // A working Execution Session on another revision keeps its Turn
            // (acceptance 11): this prompt waits in the queue, pinned, and
            // starts the next Turn in a new Execution Session.
            if sessions.turn_in_flight(chat_id)
                && sessions
                    .live_instruction_pin(chat_id)
                    .is_some_and(|live| live.as_ref() != Some(&envelope.pin()))
            {
                if request.worktree.is_some() {
                    return Ok((
                        SessionCommandStatus::Rejected,
                        Some(crate::sessions::TURN_BOUNDARY_MESSAGE.into()),
                    ));
                }
                handle.doc.push_queued_with_instructions(
                    &QueuedMessage {
                        origin: queued_origin(entry, &request),
                        id: message_id.clone(),
                        text: request.prompt.clone(),
                        attachments: request.attachments.clone(),
                        hold_for_turn_end: false,
                        issued_by: entry.issued_by.clone(),
                        issued_at: entry.issued_at,
                        edited_at: None,
                        delivery_gate: None,
                        source_chat_id: entry.source_chat_id.clone(),
                    },
                    Some(&envelope.pin()),
                )?;
                // A confirmed context reset rides the row across the Turn
                // boundary instead of an in-memory flag.
                if *confirmed {
                    handle
                        .doc
                        .set_queued_context_reset_confirmed(message_id, true)?;
                }
                handle.publish_queue();
                return Ok((
                    SessionCommandStatus::Applied,
                    Some(
                        "held until the turn ends: a different instruction revision applies \
                         from the next Turn"
                            .into(),
                    ),
                ));
            }
            if *confirmed {
                sessions.confirm_context_reset(message_id);
            }
        }
        // Worktree directive (WorktreeSpec): materialize on THIS host at
        // drain time — the durable command plane replaces the sender's
        // old blocking CreateWorktree relay RPC, whose lost reply wedged
        // the composer on "Sending…" while the run proceeded anyway.
        // `take()` resolves the request before dispatch, so the journal
        // and steer→new-turn fallbacks reuse the created path instead of
        // minting another checkout.
        let worktree_spec = request.worktree.take();
        let fresh_worktree = match &worktree_spec {
            Some(spec) => {
                let (cwd, fresh) = self.materialize_worktree(chat_id, spec).await?;
                request.cwd = cwd;
                fresh
            }
            None => None,
        };
        // Claim-on-first-command: a run for a chat with no workspace row
        // creates the row under our device id (we are about to host it).
        if let Some(ws) = self.workspace() {
            ws.claim_chat(chat_id, Some(&request.cwd))?;
            // Do not reattach a chat the user explicitly removed from its item.
            // The spaceless Mast Manager is not tied to a Space: it gets no
            // Personal Space and no work item, like a Space Manager. That
            // holds for a chat that handed the designation on before its
            // first turn ran, too: its successor's hand-off needs both
            // chats spaceless.
            let spaceless_mast_manager = || {
                ws.chat(chat_id).ok().flatten().is_some_and(|chat| {
                    let tokens = sessions.agent_tokens();
                    let store = tokens.personal_assistant();
                    chat.space_id.as_deref().is_none_or(str::is_empty)
                        && (store.designates_or_handed_off(&chat.id)
                            || store.is_assistant(&chat, || ws.read_chats().unwrap_or_default()))
                })
            };
            if ws.registry_row_state(mast_doc::KIND_WORK_ITEM_CHAT_ASSIGNMENTS, chat_id) == mast_doc::RowState::Absent
                && !crate::work_outline::writes_disabled()
                && !spaceless_mast_manager()
            {
                ws.ensure_chat_work_item_best_effort(chat_id);
            }
            // A pre-existing row (the client's createChat raced ahead)
            // still carries the repo folder — repoint it at the fresh
            // worktree, and stamp the actual `zeron/<name>` branch so
            // the footer and the title-rename flow see it.
            if let Some(wt) = &fresh_worktree {
                if let Err(err) = ws.set_chat_cwd(chat_id, &wt.path) {
                    tracing::warn!(chat = %chat_id, error = %err, "worktree cwd stamp failed");
                }
                if let Err(err) = ws.set_chat_branch(chat_id, &wt.branch) {
                    tracing::warn!(chat = %chat_id, error = %err, "worktree branch stamp failed");
                }
            }
        }
        if let Some(spec) = worktree_spec.as_ref()
            && spec.space_id.is_some()
        {
            self.complete_worktree_setup_handoff(&entry.id, chat_id, spec, fresh_worktree.as_ref());
        }
        let harness = self.harness_for_request(chat_id, &request);
        // A row with no config renders no harness glyph (and every
        // later dispatch falls back to the engine default), so stamp
        // what this run actually executes with. Claimed rows and
        // catalog-not-loaded createChats both land here; the racing
        // real createChat carries the same picked values.
        if let Some(ws) = self.workspace()
            && ws.chat_config(chat_id).is_none()
        {
            let config = mast_proto::ChatConfig { approval_rules: request.approval_rules,
                harness,
                model: request.model.clone(),
                reasoning: request.reasoning,
                model_options: request.model_options.clone(),
                sandbox: requested_sandbox,
                auto_approve: request.auto_approve,
            };
            if let Err(err) = ws.set_chat_config(chat_id, &config) {
                tracing::warn!(chat = %chat_id, error = %err, "run-config backfill failed");
            }
        }
        // The transition decision (turn boundary, context reset) depends on
        // the final cwd, so it runs after worktree materialization — still
        // before the user message exists.
        if request.instructions.is_some()
            && let Err(err) = sessions.preflight_instructions(
                chat_id,
                harness,
                &request,
                Some(message_id),
                pinned.as_ref().is_some_and(|(_, confirmed)| *confirmed),
            )
        {
            return Ok(self.reject_command(handle, &entry.id, err));
        }
        // A plain Turn's bound-Chat resume check (instruction Turns were
        // planned just above), also before the user message exists.
        if let Err(err) = sessions.preflight_resume(chat_id, &request) {
            return Ok(self.reject_command(handle, &entry.id, err));
        }
        // Timestamp canonicalization: the user message lands in
        // history at the moment the user SENT it (the entry's
        // issued_at, clamped against clock skew) — not whenever this
        // host got around to draining a queued command. Idempotent by
        // id, so the dispatch path's own execution-time write dedupes
        // to a no-op.
        if let Err(err) =
            handle.write_user_message(message_id, &request.prompt, entry.issued_at.min(now_ms()))
        {
            tracing::warn!(chat = %chat_id, error = %err, "canonical user-message write failed");
        }
        request.prompt = self.fold_prompt(fold, &request.prompt);
        // The execution scope was validated above (before any write), so
        // skip the chokepoint's second validation.
        self.dispatch_unchecked_with_guard(
            sessions,
            chat_id,
            harness,
            request,
            Some(message_id.clone()),
            dispatch_guard,
        )
        .await?;
        // A fresh user-authored turn is the deliberate action that
        // thaws a queue frozen by Cancel. Clear only after dispatch
        // succeeds so a failed send cannot silently unfreeze it.
        handle.queue_paused.store(false, Ordering::Release);
        Ok((SessionCommandStatus::Applied, None))
    }

    /// `confirmInstructionContextReset`: the user agreed that the queued row
    /// may start a fresh native session for its pinned revision. Marks the
    /// row confirmed (the mark travels into the sidecar turn entry when it
    /// dispatches), clears its reset gate, and drains the queue.
    async fn confirm_queued_context_reset(
        &self,
        handle: &Arc<ChatDocHandle>,
        queued_message_id: &str,
        revision_id: &str,
    ) -> Result<(SessionCommandStatus, Option<String>), EngineError> {
        {
            let _drain = handle.drain_lock.lock().await;
            self.with_queue_row_available(&handle.chat_id, queued_message_id, || Ok(()))?;
            let Some(row) = handle
                .doc
                .read_queue()?
                .into_iter()
                .find(|row| row.id == queued_message_id)
            else {
                return Ok((
                    SessionCommandStatus::Rejected,
                    Some("the queued message is no longer in the queue".into()),
                ));
            };
            let pinned = handle.doc.queued_instructions(queued_message_id);
            if pinned.as_ref().map(|pin| pin.revision_id.as_str()) != Some(revision_id) {
                return Ok((
                    SessionCommandStatus::Rejected,
                    Some(
                        "the queued message is pinned to a different Work Outline instruction \
                         revision"
                            .into(),
                    ),
                ));
            }
            handle
                .doc
                .set_queued_context_reset_confirmed(queued_message_id, true)?;
            if matches!(
                row.delivery_gate,
                Some(QueueDeliveryGate::InstructionContextResetRequired { .. })
            ) {
                handle
                    .doc
                    .set_queued_delivery_gate(queued_message_id, None)?;
            }
            handle.publish_queue();
        }
        if tokio::runtime::Handle::try_current().is_ok() {
            let host = self.clone();
            let handle = handle.clone();
            self.spawn_worker(async move { host.drain_queue(&handle).await });
        }
        Ok((SessionCommandStatus::Applied, None))
    }

    /// `keepQueuedInstructionSession`: the user keeps the existing native
    /// session for a queued row instead of a context reset. The row's
    /// captured pin is dropped (a row without a pin runs under its Execution
    /// Session's revision, so nothing different is ever delivered), its reset
    /// gate and confirmation are cleared, and the queue drains.
    async fn keep_queued_instruction_session(
        &self,
        handle: &Arc<ChatDocHandle>,
        queued_message_id: &str,
    ) -> Result<(SessionCommandStatus, Option<String>), EngineError> {
        {
            let _drain = handle.drain_lock.lock().await;
            self.with_queue_row_available(&handle.chat_id, queued_message_id, || Ok(()))?;
            let Some(row) = handle
                .doc
                .read_queue()?
                .into_iter()
                .find(|row| row.id == queued_message_id)
            else {
                return Ok((
                    SessionCommandStatus::Rejected,
                    Some("the queued message is no longer in the queue".into()),
                ));
            };
            handle.doc.clear_queued_instructions(queued_message_id)?;
            handle
                .doc
                .set_queued_context_reset_confirmed(queued_message_id, false)?;
            if matches!(
                row.delivery_gate,
                Some(QueueDeliveryGate::InstructionContextResetRequired { .. })
            ) {
                handle
                    .doc
                    .set_queued_delivery_gate(queued_message_id, None)?;
            }
            handle.publish_queue();
        }
        if tokio::runtime::Handle::try_current().is_ok() {
            let host = self.clone();
            let handle = handle.clone();
            self.spawn_worker(async move { host.drain_queue(&handle).await });
        }
        Ok((SessionCommandStatus::Applied, None))
    }

    /// Put a typed prompt in front of a live agent: steer it in, or — with no
    /// live steerable run — deliver the durable command as the next turn.
    /// After an engine restart `last_request` is empty too, so rebuild the run
    /// config from the chat's workspace row (zeron derived dispatch config from
    /// the chat row the same way — sessions.ts:601-620); dispatch's engine-owned
    /// resume then reattaches the prior harness conversation.
    ///
    /// A working agent that only takes prompts at a turn boundary is the
    /// exception: see [`Self::held_until_turn_end`].
    async fn deliver_prompt(
        &self,
        sessions: &SessionsEngine,
        handle: &Arc<ChatDocHandle>,
        command_id: &str,
        prompt: &str,
        message_id: Option<String>,
        issued_at: i64,
    ) -> Result<(SessionCommandStatus, Option<String>), EngineError> {
        self.deliver_prompt_folded(sessions, handle, command_id, prompt, message_id, issued_at, &[])
            .await
    }

    /// [`Self::deliver_prompt`] that also delivers `fold`: see
    /// [`Self::execute_run_folded`].
    #[allow(clippy::too_many_arguments)]
    async fn deliver_prompt_folded(
        &self,
        sessions: &SessionsEngine,
        handle: &Arc<ChatDocHandle>,
        command_id: &str,
        prompt: &str,
        message_id: Option<String>,
        issued_at: i64,
        fold: &[QueuedMessage],
    ) -> Result<(SessionCommandStatus, Option<String>), EngineError> {
        let chat_id = &handle.chat_id;
        // Keep upstream's queued-attachment rewrite and send-time canonical
        // history while preserving the personal cut's turn-boundary queue.
        let prompt = self.resolve_prompt_attachments(prompt);
        if self.held_until_turn_end(sessions, chat_id, &prompt, message_id.as_deref())? {
            return Ok((
                SessionCommandStatus::Applied,
                Some("held until the turn ends".into()),
            ));
        }
        // No live run: this steer can only start a new Turn (the fallback
        // below), under the Turn's pinned revision. Plan that Turn's
        // instructions BEFORE the user message exists, so a refusal
        // (capability, integrity, missing revision, context reset) writes
        // nothing.
        let fallback = if sessions.has_live_run(chat_id) {
            None
        } else if let Some(mut request) = self.steer_fallback_request(sessions, chat_id, &prompt) {
            // A bound Chat's scope and plain-Turn resume, checked before the
            // user message exists (the dispatch below revalidates).
            match self.validate_bound_dispatch(chat_id).await {
                Ok(None) => {}
                Ok(Some(validated)) => {
                    if let Err(err) = pin_bound_request(chat_id, &validated, &mut request) {
                        return Ok((SessionCommandStatus::Rejected, Some(err.to_string())));
                    }
                }
                Err(err) => return Ok((SessionCommandStatus::Rejected, Some(err.to_string()))),
            }
            if let Err(err) = sessions.preflight_resume(chat_id, &request) {
                return Ok((SessionCommandStatus::Rejected, Some(err.to_string())));
            }
            if let Some(pin) = sessions.followup_instruction_pin(chat_id, message_id.as_deref()) {
                let envelope = match self.resolve_instruction_pin(&pin).await {
                    Ok(envelope) => envelope,
                    Err(err) => return Ok((SessionCommandStatus::Rejected, Some(err.to_string()))),
                };
                let mut probe = request.clone();
                probe.cwd = sessions.resolve_cwd(chat_id, &probe.cwd)?;
                probe.instructions = Some(InstructionDelivery {
                    envelope,
                    transition: InstructionTransition::Fresh,
                });
                let harness = self.harness_for_request(chat_id, &probe);
                if let Err(err) = sessions.preflight_instructions(
                    chat_id,
                    harness,
                    &probe,
                    message_id.as_deref(),
                    false,
                ) {
                    return Ok(self.reject_command(handle, command_id, err));
                }
            }
            Some(request)
        } else {
            None
        };
        if let Some(message_id) = message_id.as_deref()
            && let Err(err) =
                handle.write_user_message(message_id, &prompt, issued_at.min(now_ms()))
        {
            tracing::warn!(chat = %chat_id, error = %err, "canonical user-message write failed");
        }
        let provider_prompt = self.fold_prompt(fold, &prompt);
        match sessions.steer(chat_id, &provider_prompt, message_id.clone()).await? {
            SteerOutcome::Accepted => {
                handle.queue_paused.store(false, Ordering::Release);
                Ok((SessionCommandStatus::Applied, None))
            }
            SteerOutcome::NotSteerable => {
                let request =
                    fallback.or_else(|| self.steer_fallback_request(sessions, chat_id, &prompt));
                let request = request.map(|mut request| {
                    request.prompt = provider_prompt.clone();
                    request
                });
                let Some(request) = request else {
                    return Ok((
                        SessionCommandStatus::Rejected,
                        Some("no live run and no prior run config".into()),
                    ));
                };
                let harness = self.harness_for_request(chat_id, &request);
                self.dispatch_with_source_context(sessions, chat_id, harness, request, message_id)
                    .await?;
                handle.queue_paused.store(false, Ordering::Release);
                Ok((
                    SessionCommandStatus::Applied,
                    Some("queued as new turn".into()),
                ))
            }
        }
    }

    /// Claim the queued notes the sender of `entry` left unread in this chat,
    /// so they are delivered ahead of it (see `take_foldable_for_delivery`).
    /// Empty for a command no agent chat sent. A failure to claim only means
    /// the note is delivered alone, as before.
    fn claim_foldable_rows(
        &self,
        handle: &Arc<ChatDocHandle>,
        entry: &SessionCommandEntry,
    ) -> Vec<QueuedMessage> {
        if is_revival_command(entry) {
            return Vec::new();
        }
        let revision = match &entry.payload {
            SessionCommandPayload::RunWithInstructions { instructions, .. } => Some(instructions.revision_id.as_str()),
            _ => None,
        };
        self.claim_release_rows(
            handle, entry.source_chat_id.as_deref(), revision, note_message_id(entry), entry_prompt(&entry.payload), false,
        )
    }

    /// Claim the rows a delivery of `prompt` carries: the sender's ordinary
    /// notes, and every held note when the delivery is work a person or an
    /// agent chat sent. A Mast system message (a wake, an auto-continue, the
    /// hand-off summary) never releases held notes.
    fn claim_release_rows(
        &self,
        handle: &Arc<ChatDocHandle>,
        sender: Option<&str>,
        revision: Option<&str>,
        message_id: Option<&str>,
        prompt: Option<&str>,
        queued_row: bool,
    ) -> Vec<QueuedMessage> {
        // Decided by what the delivery is, never by how a wake's text starts.
        // A queued row releases only if it was recorded as a person's own
        // message or is an agent note with a sender; a wake, a context row and
        // any row written before the record existed never do, across restarts
        // too. A command is not a row, so it keeps the event check and the
        // system-message prefix of its own text.
        let from_event = message_id.is_some_and(|id| self.inner.event_turns.is_event_message(id));
        let row_may_release = !queued_row
            || sender.is_some()
            || message_id.is_some_and(|id| handle.doc.queue_row_releases_held(id));
        let releases = !from_event
            && row_may_release
            && prompt.is_some_and(|text| !text.trim_start().starts_with(mast_proto::SYSTEM_MESSAGE_PREFIX));
        if sender.is_none() && !releases {
            return Vec::new();
        }
        match handle.doc.take_release_rows(
            sender, revision, &self.inner.config.device_id, now_ms(), releases,
        ) {
            Ok(rows) => {
                if !rows.is_empty() {
                    handle.publish_queue();
                }
                rows
            }
            Err(error) => {
                tracing::warn!(chat = %handle.chat_id, %error, "folding queued notes failed");
                Vec::new()
            }
        }
    }

    /// Land the folded rows in the transcript as their own user messages,
    /// under their row ids so recovery sees them as delivered, immediately
    /// before the note's entry (`anchor`) in one commit: the transcript reads
    /// held rows, then the note, even when the note was written first and the
    /// turn has streamed output since.
    fn write_folded_rows(&self, handle: &Arc<ChatDocHandle>, fold: &[QueuedMessage], anchor: Option<&str>) {
        if fold.is_empty() {
            return;
        }
        let entries: Vec<SessionMessageEntry> = fold
            .iter()
            .map(|row| SessionMessageEntry {
                id: row.id.clone(),
                role: MessageRole::User,
                parts: vec![MessagePart::Text { id: "t0".into(), text: self.resolve_prompt_attachments(&row.text) }],
                created_at: row.issued_at.min(now_ms()),
                device_id: handle.device_id.clone(),
                status: Some(MessageStatus::Complete),
                continuation_of: None,
            })
            .collect();
        if let Some(anchor) = anchor {
            let anchored = handle
                .doc
                .read_entries()
                .is_ok_and(|existing| existing.iter().any(|entry| entry.id == anchor));
            if !anchored {
                tracing::warn!(chat = %handle.chat_id, anchor, "folded rows anchor not in the transcript; appending");
            }
        }
        if let Err(error) = handle.doc.insert_messages_before(anchor.unwrap_or_default(), &entries) {
            tracing::warn!(chat = %handle.chat_id, %error, "folded rows write failed");
        }
    }

    /// The one prompt the provider gets: folded rows oldest first, then the note.
    fn fold_prompt(&self, fold: &[QueuedMessage], note: &str) -> String {
        if fold.is_empty() {
            return note.to_owned();
        }
        let mut parts: Vec<String> = Vec::new();
        for row in fold {
            // Prompt-only: the provider learns how stale a held note is, the
            // transcript keeps the row text as written.
            if let Some(QueueDeliveryGate::HeldUntilWork { since_ms }) = &row.delivery_gate {
                parts.push(held_since_line(*since_ms));
            }
            parts.push(self.resolve_prompt_attachments(&row.text).to_string());
        }
        if fold.iter().any(is_held_row) && !mast_proto::is_relayed_or_system_message(note) {
            parts.push(HELD_BOUNDARY_LINE.to_owned());
        }
        parts.push(note.to_owned());
        parts.join("\n\n")
    }

    /// Settle the claims `claim_foldable_rows` left. The provider accepted the
    /// delivery: the rows are delivered, so their claims are cleared. Anything
    /// else (an error, a rejection, quota or a busy turn, a note held for the
    /// turn end): the rows go back to the head in their original order and the
    /// retry folds them again.
    fn settle_folded_rows(
        &self,
        handle: &Arc<ChatDocHandle>,
        folded: Vec<QueuedMessage>,
        delivered: &Result<(SessionCommandStatus, Option<String>), EngineError>,
        entry: &SessionCommandEntry,
    ) {
        if folded.is_empty() {
            return;
        }
        let accepted = matches!(delivered,
            Ok((SessionCommandStatus::Applied, resolution))
                if !resolution.as_deref().is_some_and(|text| text.starts_with("held until") || text == "queue"));
        if accepted {
            // Written only now that the provider took the delivery, then the
            // claims go; a crash between the two is recovered behind review.
            self.write_folded_rows(handle, &folded, note_message_id(entry));
            for row in &folded {
                if let Err(error) = handle.doc.clear_delivery_claim(&row.id) {
                    tracing::warn!(chat = %handle.chat_id, row = %row.id, %error, "folded claim not cleared");
                }
            }
        } else if let Err(error) = handle.doc.restore_folded_rows(&folded) {
            tracing::warn!(chat = %handle.chat_id, %error, "folded rows not restored");
        }
        handle.publish_queue();
    }

    /// The run config a steer that falls back to a new Turn dispatches with:
    /// the last request (instructions stripped), else the chat row.
    fn steer_fallback_request(
        &self,
        sessions: &SessionsEngine,
        chat_id: &str,
        prompt: &str,
    ) -> Option<mast_proto::RunRequest> {
        let mut request = sessions
            .last_request(chat_id)
            .or_else(|| self.request_from_chat_row(chat_id, prompt))?;
        request.prompt = prompt.to_string();
        request.resume = None; // dispatch re-derives the harness session
        // A reused config must not re-inline the PREVIOUS turn's images;
        // this prompt's own refs (if any) ride its text.
        request.attachments = Vec::new();
        self.apply_chat_approval(chat_id, &mut request);
        self.follow_manager_setting(chat_id, &mut request);
        Some(request)
    }

    /// Choose an automatic message's delivery while holding the chat's
    /// delivery lock. A failed steer is held if the turn is still active.
    #[allow(clippy::too_many_arguments)]
    async fn deliver_auto_message(
        &self,
        sessions: &SessionsEngine,
        handle: &Arc<ChatDocHandle>,
        entry: &SessionCommandEntry,
        request: &mast_proto::RunRequest,
        message_id: &str,
        instructions: Option<&InstructionRevisionPin>,
        fold: &[QueuedMessage],
    ) -> Result<(SessionCommandStatus, Option<String>), EngineError> {
        let chat_id = &handle.chat_id;
        let mut request = request.clone();
        self.resolve_request_attachments(&mut request);
        let prompt = self.resolve_prompt_attachments(&request.prompt);
        let prompt = prompt.as_str();
        let dispatch_guard = sessions.lock_dispatch(chat_id).await;
        let awaiting = || sessions.session_status(chat_id).is_some_and(|session|
            session.status == mast_proto::SessionStatus::AwaitingInput);
        if awaiting() {
            return Ok((SessionCommandStatus::Rejected,
                Some("chat is waiting for an answer; use respond_to_input".into())));
        }
        if sessions.turn_in_flight(chat_id) {
            let same_revision = instructions.is_none_or(|pin| sessions.live_instruction_pin(chat_id)
                .is_some_and(|live| live.as_ref() == Some(pin)));
            if same_revision && request.attachments.is_empty()
                && sessions.steers_mid_turn(self.harness_for(chat_id))
            {
                let steer_prompt = self.fold_prompt(fold, prompt);
                if matches!(sessions.steer_automatic(chat_id, &steer_prompt, Some(message_id.to_owned())).await?, SteerOutcome::Accepted) {
                    handle.queue_paused.store(false, Ordering::Release);
                    return Ok((SessionCommandStatus::Applied, Some("steer".into())));
                }
            }
            if awaiting() {
                return Ok((SessionCommandStatus::Rejected,
                    Some("chat is waiting for an answer; use respond_to_input".into())));
            }
            if sessions.turn_in_flight(chat_id) {
                let releases = entry.source_chat_id.is_none()
                    && !is_revival_command(entry)
                    && !prompt.trim_start().starts_with(mast_proto::SYSTEM_MESSAGE_PREFIX);
                let queued = sessions.unless_awaiting_input(chat_id, ||
                    handle.doc.push_queued_marked(&QueuedMessage {
                        origin: queued_origin(entry, &request),
                        id: message_id.to_owned(), text: prompt.to_owned(), attachments: request.attachments.clone(),
                        hold_for_turn_end: true, issued_by: entry.issued_by.clone(),
                        issued_at: entry.issued_at, edited_at: None, delivery_gate: None,
                        source_chat_id: entry.source_chat_id.clone(),
                    }, instructions, releases));
                let Some(queued) = queued else {
                    return Ok((SessionCommandStatus::Rejected,
                        Some("chat is waiting for an answer; use respond_to_input".into())));
                };
                queued?;
                handle.publish_queue();
                return Ok((SessionCommandStatus::Applied, Some("queue".into())));
            }
        }
        request.prompt = prompt.to_owned();
        request.resume = None;
        let (status, resolution) = self.execute_run_folded(sessions, handle, entry, request,
            &message_id.to_owned(), instructions.map(|pin| (pin, false)), Some(&dispatch_guard), fold).await?;
        if status == SessionCommandStatus::Applied {
            let delivery = if resolution.as_deref().is_some_and(|text| text.starts_with("held until")) {
                "queue"
            } else { "run" };
            Ok((status, Some(delivery.into())))
        } else {
            Ok((status, resolution))
        }
    }

    /// Put `prompt` in the pending-message queue instead of a run mailbox when
    /// the agent is working and takes prompts only between turns. `true` when it
    /// was queued.
    ///
    /// A turn-boundary agent has no mid-turn mailbox: what it has is a next
    /// prompt. Posting into the run's mailbox anyway made delivery depend on how
    /// the turn ended — a turn that was interrupted or errored discarded the
    /// mailbox, and the message sat in the transcript looking sent, unread. The
    /// queue is the honest home: shown as pending rather than sent, editable,
    /// and flushed by the turn-end watcher, which is where [`Self::drain_queue`]
    /// already sends a typed message for exactly this agent. `steers_mid_turn`
    /// is a catalog lookup — no spawn, no probe.
    fn held_until_turn_end(
        &self,
        sessions: &SessionsEngine,
        chat_id: &str,
        prompt: &str,
        message_id: Option<&str>,
    ) -> Result<bool, EngineError> {
        // A persistent session parked BETWEEN turns DOES take the next prompt
        // through its mailbox (the warm-child fast path), so the question is
        // whether a turn is in flight — including one parked on a question,
        // which is the state a question's own follow-up arrives in. An empty
        // prompt is no message to queue.
        if !sessions.turn_in_flight(chat_id)
            || prompt.trim().is_empty()
            || sessions.steers_mid_turn(self.harness_for(chat_id))
        {
            return Ok(false);
        }
        let handle = self.open(chat_id)?;
        let id = message_id.map(str::to_string).unwrap_or_else(new_id);
        handle.doc.push_queued_marked(
            &QueuedMessage {
                origin: Default::default(),
                id,
                text: prompt.to_string(),
                attachments: Vec::new(),
                hold_for_turn_end: false,
                issued_by: self.inner.config.device_id.clone(),
                issued_at: now_ms(),
                edited_at: None,
                delivery_gate: None,
                source_chat_id: None,
            },
            None,
            !prompt.trim_start().starts_with(mast_proto::SYSTEM_MESSAGE_PREFIX),
        )?;
        handle.publish_queue();
        Ok(true)
    }

    async fn capture_source_context(&self, cwd: &str) -> Option<ConversationSourceContext> {
        let repos = self.inner.repos.get()?;
        let path = Path::new(cwd);
        let identity = repos.checkout_identity(path).await.ok()?;
        let branch = repos.current_branch(path).await.ok()?;
        let head_sha = repos.head_sha(path).await.ok().flatten();
        let canonical_cwd = std::fs::canonicalize(path)
            .unwrap_or_else(|_| path.to_path_buf())
            .to_string_lossy()
            .into_owned();
        Some(ConversationSourceContext {
            checkout_id: identity.id,
            repo_root: identity.root.to_string_lossy().into_owned(),
            cwd: canonical_cwd,
            branch,
            head_sha,
            observed_at: chrono::Utc::now(),
        })
    }

    /// A Manager whose project keeps "Manager runs read-only" on (the default)
    /// never edits or builds. Applied to the run request wherever one is built
    /// or dispatched (first send, queue drain, retry, session revival, steer
    /// fallback), whatever the chat's stored config says, so the harness
    /// itself refuses file-writing and shell tools. The setting is read at each
    /// dispatch, so a change applies from the next run, never mid-turn. With
    /// the setting off the run keeps the chat's own sandbox. Idempotent.
    ///
    /// A Lead is restricted the same way, always: its stored config is the cap
    /// for its Workers, so only its own runs are read-only.
    fn restrict_manager_request(&self, chat_id: &str, request: &mut mast_proto::RunRequest) {
        let Some(workspace) = self.workspace() else { return };
        if workspace.manager_runs_read_only(chat_id) || workspace.chat_is_lead(chat_id) {
            request.restrict_to_read_only();
        } else if let Some(kind) =
            workspace.standing_role_of_chat(chat_id).map(|role| role.role).filter(|kind| kind.is_check_role())
        {
            // A Reviewer or Verifier never runs wider than its parent lets a
            // child run (a Reviewer at most workspace-write and never on
            // Auto), whatever the send asked: this also caps the first send of
            // an adopted chat that had no stored config to narrow.
            let parent = workspace
                .live_parent(chat_id)
                .or_else(|| workspace.chat(chat_id).ok().flatten().and_then(|chat| chat.parent_chat_id));
            let parent_config = parent.as_deref().and_then(|id| workspace.chat_config(id));
            let parent_is_lead = parent.as_deref().is_some_and(|id| workspace.chat_is_lead(id));
            (request.sandbox, request.auto_approve) = crate::agent_tools::narrow_check_role_run(
                kind,
                request.sandbox,
                request.auto_approve,
                parent_config.as_ref(),
                parent_is_lead,
            );
        }
    }

    /// The other half of [`Self::restrict_manager_request`]: a request rebuilt
    /// from an earlier run (steer and input fallback, retry, crash revival)
    /// carries that run's sandbox, which was read-only only because the
    /// setting was on then. For a Manager whose project has turned the setting
    /// off, the sandbox is the chat's stored one again, which is what the queue
    /// drain and a rebuild after a restart already use. It never goes beyond
    /// that, though it can exceed a narrower sandbox a sender chose for one
    /// send; a chat with no stored config keeps its request. A Manager with the
    /// setting on is restricted at dispatch whatever this does. A chat that is
    /// no Manager keeps its request, whose sandbox a send may have chosen.
    pub(crate) fn follow_manager_setting(&self, chat_id: &str, request: &mut mast_proto::RunRequest) {
        let Some(workspace) = self.workspace() else { return };
        if !workspace.chat_is_manager(chat_id) || workspace.manager_runs_read_only(chat_id) {
            return;
        }
        if let Some(config) = workspace.chat_config(chat_id) {
            request.sandbox = config.sandbox;
        }
    }

    /// Every fresh harness dispatch crosses this boundary, including
    /// steer/input fallbacks and crash recovery. Capture immediately before
    /// dispatch so the conversation records the checkout the harness will
    /// actually observe, rather than whichever checkout state was current on
    /// an earlier turn.
    ///
    /// It is also the execution-scope chokepoint (contract 6.3): a bound
    /// Chat's binding is validated here and `request.cwd` is overwritten with
    /// the validated execution root, whatever the caller rebuilt the request
    /// from (last request, chat row, queue row). A failure is an error, never
    /// a fallback.
    pub(crate) async fn dispatch_with_source_context(
        &self,
        sessions: &SessionsEngine,
        chat_id: &str,
        harness: HarnessId,
        mut request: mast_proto::RunRequest,
        message_id: Option<String>,
    ) -> Result<String, EngineError> {
        if let Some(validated) = self.validate_bound_dispatch(chat_id).await? {
            pin_bound_request(chat_id, &validated, &mut request)?;
        }
        self.dispatch_unchecked(sessions, chat_id, harness, request, message_id)
            .await
    }

    pub(crate) async fn dispatch_retry_with_source_context(
        &self, sessions: &SessionsEngine, chat_id: &str, harness: HarnessId,
        mut request: mast_proto::RunRequest, message_id: String, error_entry_id: String,
    ) -> Result<String, EngineError> {
        self.restrict_manager_request(chat_id, &mut request);
        if let Some(validated) = self.validate_bound_dispatch(chat_id).await? {
            pin_bound_request(chat_id, &validated, &mut request)?;
        }
        if let Some(workspace) = self.workspace()
            && let Some(context) = self.capture_source_context(&request.cwd).await
            && let Err(err) = workspace.set_chat_source_context(chat_id, &context)
        {
            tracing::warn!(chat = %chat_id, error = %err, "conversation source stamp failed");
        }
        sessions.dispatch_retry(chat_id, harness, request, message_id, error_entry_id).await
    }

    /// [`Self::dispatch_with_source_context`] for a request whose execution
    /// scope the caller already validated.
    async fn dispatch_unchecked(
        &self,
        sessions: &SessionsEngine,
        chat_id: &str,
        harness: HarnessId,
        request: mast_proto::RunRequest,
        message_id: Option<String>,
    ) -> Result<String, EngineError> {
        self.dispatch_unchecked_with_guard(sessions, chat_id, harness, request, message_id, None).await
    }

    async fn dispatch_unchecked_with_guard(
        &self, sessions: &SessionsEngine, chat_id: &str, harness: HarnessId,
        mut request: mast_proto::RunRequest, message_id: Option<String>,
        dispatch_guard: Option<&tokio::sync::OwnedMutexGuard<()>>,
    ) -> Result<String, EngineError> {
        self.restrict_manager_request(chat_id, &mut request);
        self.stamp_dispatch_source(chat_id, &request).await;
        match dispatch_guard {
            Some(guard) => sessions.dispatch_with_guard(chat_id, harness, request, message_id, guard).await,
            None => sessions.dispatch(chat_id, harness, request, message_id).await,
        }
    }

    async fn stamp_dispatch_source(&self, chat_id: &str, request: &mast_proto::RunRequest) {
        if let Some(workspace) = self.workspace()
            && let Some(context) = self.capture_source_context(&request.cwd).await
            && let Err(err) = workspace.set_chat_source_context(chat_id, &context)
        {
            tracing::warn!(chat = %chat_id, error = %err, "conversation source stamp failed");
        }
    }

    /// Create (or reuse) the isolated worktree a Run's [`mast_proto::WorktreeSpec`]
    /// asks for, returning the resolved cwd plus the fresh worktree when one was
    /// actually created. Reuse guard: a chat whose row already points inside a
    /// linked worktree of the same repo keeps it — a duplicate Run (client retry
    /// after a lost ack, ledger reset) must not mint a second checkout.
    async fn materialize_worktree(
        &self,
        chat_id: &str,
        spec: &mast_proto::WorktreeSpec,
    ) -> Result<(String, Option<mast_proto::Worktree>), EngineError> {
        if let Some(ws) = self.workspace()
            && let Ok(Some(chat)) = ws.chat(chat_id)
            && let Some(cwd) = chat.cwd
            && cwd != spec.repo_path
            && crate::workspace_host::linked_worktree_root(std::path::Path::new(&cwd)).as_deref()
                == Some(spec.repo_path.as_str())
        {
            tracing::info!(chat = %chat_id, cwd = %cwd, "worktree spec: reusing the chat's existing worktree");
            return Ok((cwd, None));
        }
        let repos = self
            .inner
            .repos
            .get()
            .ok_or_else(|| EngineError::Other("repos engine not wired".into()))?;
        let worktree = repos
            .create_worktree(std::path::Path::new(&spec.repo_path), &spec.base)
            .await?;
        tracing::info!(
            chat = %chat_id,
            path = %worktree.path,
            branch = %worktree.branch,
            "worktree materialized for run"
        );
        Ok((worktree.path.clone(), Some(worktree)))
    }

    fn complete_worktree_setup_handoff(
        &self,
        command_id: &str,
        chat_id: &str,
        spec: &mast_proto::WorktreeSpec,
        fresh_worktree: Option<&mast_proto::Worktree>,
    ) {
        let Some((project_actions, terminals)) = self.inner.project_action_runtime.get() else {
            return;
        };
        let outcome = match (spec.space_id.as_deref(), fresh_worktree) {
            (Some(space_id), Some(worktree)) => self
                .resolve_and_launch_worktree_setup(
                    project_actions,
                    terminals,
                    space_id,
                    spec,
                    worktree,
                )
                .unwrap_or_else(|err| ProjectActionSetupHandoff {
                    setup_action: None,
                    setup_error: Some(err.to_string()),
                }),
            _ => ProjectActionSetupHandoff {
                setup_action: None,
                setup_error: None,
            },
        };
        project_actions.complete_setup_handoff(command_id, chat_id, outcome);
    }

    fn resolve_and_launch_worktree_setup(
        &self,
        project_actions: &ProjectActionsStore,
        terminals: &Terminals,
        space_id: &str,
        spec: &mast_proto::WorktreeSpec,
        worktree: &mast_proto::Worktree,
    ) -> Result<ProjectActionSetupHandoff, EngineError> {
        let workspace = self
            .workspace()
            .ok_or_else(|| EngineError::Other("workspace host not wired".into()))?;
        let space = workspace
            .space(space_id)?
            .ok_or_else(|| EngineError::Other("Project not found".into()))?;
        if space.device_id != self.inner.config.device_id {
            return Err(EngineError::Other(
                "Project belongs to another device".into(),
            ));
        }
        let project_root = std::fs::canonicalize(&space.path)?;
        let requested_root = std::fs::canonicalize(&spec.repo_path)?;
        if project_root != requested_root {
            return Err(EngineError::Other(
                "Project path does not match worktree repository".into(),
            ));
        }
        // The store keys configuration by the original Space path, which may
        // be a symlink. Keep canonical paths for validation and execution only.
        let setup_action = project_actions
            .setup_action(space_id, std::path::Path::new(&space.path))?
            .map(|action| {
                launch_project_setup_action(
                    terminals,
                    &action,
                    &project_root,
                    std::path::Path::new(&worktree.path),
                    120,
                    32,
                )
            })
            .transpose()?;
        Ok(ProjectActionSetupHandoff {
            setup_action,
            setup_error: None,
        })
    }

    /// A steer-turned-run with no in-process `last_request` (engine restarted
    /// since the last turn): rebuild the run config from the chat's workspace
    /// row — cwd from the row, model/reasoning/options/sandbox from its config
    /// (composer defaults otherwise). `None` without a workspace host or row.
    // (Also the RespondInput dead-run fallback's config source.)
    pub(crate) fn request_from_chat_row(
        &self,
        chat_id: &str,
        prompt: &str,
    ) -> Option<mast_proto::RunRequest> {
        let workspace = self.workspace()?;
        let chat = match workspace.chat(chat_id) {
            Ok(chat) => chat?,
            Err(err) => {
                tracing::warn!(chat = %chat_id, error = %err, "workspace chat read failed");
                return None;
            }
        };
        // A bound Chat runs in its captured execution root (the dispatch
        // chokepoint validates it); it never gets an empty cwd that a harness
        // would resolve against the engine's own directory (fallback F4).
        let cwd = match self.bound_execution_root(chat_id) {
            Some(root) if root.is_empty() => {
                tracing::warn!(chat = %chat_id, "bound chat has an empty execution root");
                return None;
            }
            Some(root) => root,
            None => chat.cwd.unwrap_or_default(),
        };
        let config = chat.config;
        Some(mast_proto::RunRequest {
            origin: Default::default(),
            scheduled_task: None, scheduled_notion_writes: None, approval_rules: config.as_ref().is_some_and(|c| c.approval_rules),
            prompt: prompt.to_string(),
            harness: config.as_ref().map(|c| c.harness),
            model: config.as_ref().and_then(|c| c.model.clone()),
            reasoning: config.as_ref().and_then(|c| c.reasoning),
            model_options: config
                .as_ref()
                .map(|c| c.model_options.clone())
                .unwrap_or_default(),
            cwd,
            sandbox: config
                .as_ref()
                .map(|c| c.sandbox)
                .unwrap_or(mast_proto::SandboxLevel::WorkspaceWrite),
            auto_approve: config.as_ref().is_some_and(|c| c.auto_approve),
            attachments: Vec::new(),
            resume: None,
            fork_from: None,
            worktree: None,
            instructions: None,
        })
    }

    /// Engine-initiated continuation turns (queue promotion, steer-turned-run,
    /// dead-run answers and crash auto-resume) reuse
    /// a prior request, which would freeze the approval mode the chat had at
    /// its LAST explicit send. The chat row's `config.autoApprove` is the
    /// user's current choice — a mid-chat toggle applies from the next turn —
    /// so a configured row overrides the carried value. Config-less rows keep
    /// whatever the request carried. Explicit composer `Run` commands are NOT
    /// passed through here: they already resolved the chat's value at send
    /// time, and a just-toggled value may not have synced to this host yet.
    pub(crate) fn apply_chat_approval(&self, chat_id: &str, request: &mut mast_proto::RunRequest) {
        if let Some(config) = self.workspace().and_then(|ws| ws.chat_config(chat_id)) {
            request.auto_approve = config.auto_approve;
            request.approval_rules = config.approval_rules;
        }
    }

    fn save_snapshot(&self, handle: &ChatDocHandle) {
        if handle.retired.load(Ordering::Relaxed) {
            // A chat2 seed replaced this lineage on disk; persisting this
            // handle's fat doc would clobber the thin one. But retired with
            // NO thin lineage on disk (a stuck handle from the born-gen2
            // race) means this doc is its transcript's only copy — skipping
            // the save turned an app quit into total loss (2026-08-11);
            // persist it, and let the adopt path convert it on reopen.
            let thin_on_disk = matches!(
                self.inner.store.load_snapshot_with_cursor(&handle.chat_id),
                Ok(Some((_, _, epoch))) if epoch >= crate::chat2_host::CHAT2_DOC_EPOCH
            );
            if thin_on_disk {
                return;
            }
        }
        if let Some(persistence) = &handle.persistence {
            persistence.flush_sync();
            return;
        }
        match handle.doc.export_snapshot() {
            Ok(bytes) => {
                handle.snapshot_bytes.store(bytes.len(), Ordering::Relaxed);
                if let Err(err) = self.inner.store.save_snapshot(&handle.chat_id, &bytes) {
                    tracing::warn!(chat = %handle.chat_id, error = %err, "snapshot save failed");
                }
            }
            Err(err) => {
                tracing::warn!(chat = %handle.chat_id, error = %err, "snapshot export failed");
            }
        }
    }

    /// Persist every open doc now (shutdown path; bypasses the debounce).
    pub fn flush_all(&self) {
        let handles: Vec<_> = lock(&self.inner.handles).values().cloned().collect();
        for handle in handles {
            self.save_snapshot(&handle);
        }
    }

    /// Close all account-scoped room memberships before graceful engine
    /// draining. Auth-aware join supervisors will not install a late client.
    pub fn disconnect_edge(&self) {
        self.inner.edge_disconnected.store(true, Ordering::Release);
        let handles: Vec<_> = lock(&self.inner.handles).values().cloned().collect();
        for handle in handles {
            lock(&handle.chat2).take();
            // Retain the durable subscription through agent shutdown cleanup.
        }
    }
}

/// Extract a custom instruction only from a single provider approval. Ordinary
/// choice questions keep their existing answer validation.
fn approval_reply_prompt(questions: &[UserInputQuestion], answers: &[UserInputAnswer]) -> Option<String> {
    let [question] = questions else { return None; };
    let [answer] = answers else { return None; };
    let [label] = answer.labels.as_slice() else { return None; };
    let header = question.header.trim_end_matches(" (subagent)");
    let approval = question.command_approval.is_some()
        || matches!(header, "Approve command" | "Approve permissions" | "Approve file change" | "Approve tool" | "Permission");
    if !approval || label.trim().is_empty()
        || question.options.iter().any(|option| option.eq_ignore_ascii_case(label.trim()))
    {
        return None;
    }
    Some(label.trim().to_owned())
}

/// The resumed-turn prompt for answers to a question whose run died: each
/// answer paired with its question text so the reattached conversation reads
/// naturally. Pure.
pub fn respond_input_prompt(
    questions: &[UserInputQuestion],
    answers: &[UserInputAnswer],
) -> String {
    let mut lines = vec!["Answering your earlier question:".to_string()];
    for answer in answers {
        let picked = answer.labels.join(", ");
        let question = questions
            .iter()
            .find(|q| q.id == answer.question_id)
            .map(|q| q.question.trim())
            .filter(|q| !q.is_empty());
        match question {
            Some(question) => lines.push(format!("{question} — {picked}")),
            None => lines.push(picked),
        }
    }
    lines.join("\n")
}

/// Percent-encode one URL path segment of a sidecar part id. PART_RE's
/// alphabet includes `#` and `:` — legal in R2 keys and doc refs, but a raw
/// `#` in a URL is a fragment delimiter (the request would silently hit the
/// truncated key, colliding parts). The Worker decodes before validating.
fn encode_part_segment(part_id: &str) -> String {
    let mut out = String::with_capacity(part_id.len());
    for byte in part_id.bytes() {
        match byte {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => {
                out.push(byte as char)
            }
            _ => out.push_str(&format!("%{byte:02X}")),
        }
    }
    out
}

#[cfg(test)]
mod approval_reply_tests {
    use super::*;

    #[test]
    fn custom_reply_overrides_approval_but_preserves_choice_validation() {
        let mut question = UserInputQuestion { permission: None,
            id: "q".into(), header: "Approve command (subagent)".into(),
            question: "Run it?".into(), options: vec!["Yes".into(), "No".into()],
            multi_select: false, approval_scope: None, allow_custom: false, command_approval: None,
        };
        let answer = |label: &str| vec![UserInputAnswer {
            question_id: "q".into(), labels: vec![label.into()],
        }];
        for label in ["Yes", "no", "", "  "] {
            assert_eq!(approval_reply_prompt(&[question.clone()], &answer(label)), None);
        }
        assert_eq!(approval_reply_prompt(&[question.clone()], &answer("  Try another approach  ")),
            Some("Try another approach".into()));
        question.header = "Pick".into();
        assert_eq!(approval_reply_prompt(&[question], &answer("Try another approach")), None);
    }
}

#[cfg(test)]
mod tool_blob_cache_tests {
    use super::*;

    fn host(store: Arc<DocsStore>) -> DocHost {
        DocHost::new(
            store,
            DocHostConfig {
                device_id: "dev-test".into(),
                default_harness: HarnessId::Mock,
                edge: None,
            },
        )
    }

    #[tokio::test]
    async fn queue_append_waits_for_drain_to_remove_the_previous_row() {
        let dir = tempfile::tempdir().unwrap();
        let host = host(Arc::new(DocsStore::open(dir.path()).unwrap()));
        host.queue_message("chat-queue-race", "first", Vec::new()).unwrap();
        let handle = host.open("chat-queue-race").unwrap();
        let first = handle.doc.read_queue().unwrap()[0].id.clone();
        let drain = handle.drain_lock.lock().await;
        let other = host.clone();
        let (started, waiting) = tokio::sync::oneshot::channel();
        let append = tokio::spawn(async move {
            started.send(()).unwrap();
            other.queue_message_with_id("chat-queue-race", "second", "second", Vec::new(), true).await
        });
        waiting.await.unwrap();
        assert!(!append.is_finished());
        assert_eq!(handle.doc.take_queued(&first).unwrap().unwrap().text, "first");
        drop(drain);
        append.await.unwrap().unwrap();
        let rows = handle.doc.read_queue().unwrap();
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].text, "second");
        assert_eq!(handle.doc.take_queued("second").unwrap().unwrap().text, "second");
    }

    #[tokio::test]
    async fn a_build_wake_redelivered_with_its_stable_id_is_queued_once() {
        let dir = tempfile::tempdir().unwrap();
        let host = host(Arc::new(DocsStore::open(dir.path()).unwrap()));
        let id = "build-wake-job-1";
        host.queue_build_job_wake("owner", "build finished", id).unwrap();
        host.queue_build_job_wake("owner", "build finished", id).unwrap();
        let rows = host.open("owner").unwrap().doc.read_queue().unwrap();
        assert_eq!(rows.iter().filter(|row| row.id == id).count(), 1, "a repeat is the same wake");
        // A successor has its own queue, so the same id queues there: the waiter's wake state,
        // copied at a hand-off, is what stops a delivered wake being sent to it.
        host.queue_build_job_wake("successor", "build finished", id).unwrap();
        let rows = host.open("successor").unwrap().doc.read_queue().unwrap();
        assert_eq!(rows.iter().filter(|row| row.id == id).count(), 1);
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn command_ingress_waits_for_final_archive_check() {
        let dir = tempfile::tempdir().unwrap();
        let host = host(Arc::new(DocsStore::open(dir.path()).unwrap()));
        let chat_id = "worker-ingress";
        let handle = host.open(chat_id).unwrap();
        let (starting, started) = std::sync::mpsc::channel();
        let (done, finished) = std::sync::mpsc::channel();
        let blocked = {
            let _archive_check = lock(&handle.work_ingress);
            let runtime = tokio::runtime::Handle::current();
            let submit = std::thread::spawn(move || {
                let _runtime = runtime.enter();
                starting.send(()).unwrap();
                let result = host.queue_command(chat_id, SessionCommandPayload::Steer {
                    prompt: "queued as the archive is checking".into(),
                    message_id: None,
                });
                done.send(result).unwrap();
            });
            started.recv().unwrap();
            assert!(finished.recv_timeout(std::time::Duration::from_millis(100)).is_err());
            assert!(handle.doc.read_commands().unwrap().is_empty());
            submit
        };
        assert!(finished.recv_timeout(std::time::Duration::from_secs(5)).unwrap().is_ok());
        blocked.join().unwrap();
        assert_eq!(handle.doc.read_commands().unwrap().len(), 1);
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn retry_ingress_waits_for_final_archive_check() {
        let dir = tempfile::tempdir().unwrap();
        let host = host(Arc::new(DocsStore::open(dir.path()).unwrap()));
        let chat_id = "worker-retry";
        let handle = host.open(chat_id).unwrap();
        handle.doc.queue_command(&SessionCommandEntry {
            id: "failed-send".into(),
            payload: SessionCommandPayload::Steer {
                prompt: "retry the pending work".into(),
                message_id: Some("message".into()),
            },
            issued_by: "dev-test".into(),
            issued_at: now_ms(),
            based_on: None,
            expires_at: None,
            status: SessionCommandStatus::Rejected,
            resolution: Some("interrupted before completion".into()),
            source_chat_id: None,
        }).unwrap();
        let (starting, started) = std::sync::mpsc::channel();
        let (done, finished) = std::sync::mpsc::channel();
        let submit = {
            let _archive_check = lock(&handle.work_ingress);
            let submit = std::thread::spawn(move || {
                starting.send(()).unwrap();
                done.send(host.retry_delivery(chat_id)).unwrap();
            });
            started.recv().unwrap();
            assert!(finished.recv_timeout(std::time::Duration::from_millis(100)).is_err());
            assert!(!DocHost::session_doc_has_queued_turn(handle.doc()).unwrap());
            submit
        };
        assert!(finished.recv_timeout(std::time::Duration::from_secs(5)).unwrap().is_ok());
        submit.join().unwrap();
        assert!(DocHost::session_doc_has_queued_turn(handle.doc()).unwrap());
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn relay_and_chat2_import_wait_for_final_archive_check() {
        let dir = tempfile::tempdir().unwrap();
        let host = host(Arc::new(DocsStore::open(dir.path()).unwrap()));
        let handle = host.open("worker-synced").unwrap();
        for relay in [false, true] {
            let (starting, started) = std::sync::mpsc::channel();
            let (admitted, admission) = std::sync::mpsc::channel();
            let (finish, finish_work) = std::sync::mpsc::channel();
            let submit = {
                let _archive_check = lock(&handle.work_ingress);
                let handle = handle.clone();
                let submit = std::thread::spawn(move || {
                    starting.send(()).unwrap();
                    let wait = || {
                        admitted.send(()).unwrap();
                        finish_work.recv().unwrap();
                    };
                    if relay {
                        let _work = handle.admit_relayed_work();
                        wait();
                    } else {
                        handle.import_transcript(wait);
                    }
                });
                started.recv().unwrap();
                assert!(admission.recv_timeout(std::time::Duration::from_millis(100)).is_err());
                submit
            };
            admission.recv_timeout(std::time::Duration::from_secs(5)).unwrap();
            assert_eq!(handle.has_relayed_work(), relay);
            finish.send(()).unwrap();
            submit.join().unwrap();
            assert!(!handle.has_relayed_work());
        }
    }

    #[tokio::test]
    async fn upload_caches_output_and_diff_across_host_reopen() {
        let dir = tempfile::tempdir().unwrap();
        let store = Arc::new(DocsStore::open(dir.path()).unwrap());
        let first = host(store.clone());
        let diff = mast_proto::ToolDiff {
            path: "src/main.rs".into(),
            old_text: Some("before\n".into()),
            new_text: "after\n".into(),
            unified_diff: None,
        };
        first.upload_tool_sidecar(
            "chat-1",
            mast_doc::SidecarPayload {
                part_id: "call#1".into(),
                output: Some("full output".into()),
                diff: Some(diff.clone()),
            },
        );
        drop(first);

        let reopened = host(store);
        assert_eq!(
            reopened.fetch_tool_blob("chat-1/call#1").await.unwrap(),
            "full output"
        );
        let encoded = reopened
            .fetch_tool_blob("chat-1/call#1.diff")
            .await
            .unwrap();
        assert_eq!(
            serde_json::from_str::<mast_proto::ToolDiff>(&encoded).unwrap(),
            diff
        );
    }

    #[test]
    fn cache_rejects_path_traversal_refs() {
        let dir = tempfile::tempdir().unwrap();
        let host = host(Arc::new(DocsStore::open(dir.path()).unwrap()));
        for blob_ref in ["../part", "chat/../part", "chat/path/to/part", "chat/.diff"] {
            assert!(
                host.cache_tool_blob(blob_ref, "secret").is_err(),
                "{blob_ref}"
            );
        }
        assert!(!dir.path().join("part").exists());
    }
}

#[cfg(test)]
mod transfer_progress_tests {
    use super::{DocHost, DocHostConfig, TransferProgressGuard};
    use std::sync::Arc;

    fn host() -> (tempfile::TempDir, DocHost) {
        let dir = tempfile::tempdir().expect("tempdir");
        let store = Arc::new(mast_sync::DocsStore::open(dir.path()).expect("store opens"));
        let host = DocHost::new(
            store,
            DocHostConfig {
                device_id: "dev-test".into(),
                default_harness: mast_proto::HarnessId::Mock,
                edge: None,
            },
        );
        (dir, host)
    }

    #[tokio::test]
    async fn whale_snapshot_opens_and_reopens_without_network() {
        let (_dir, host) = host();
        let source = mast_doc::SessionDoc::init("persisted-whale").unwrap();
        for i in 0..2000 {
            source
                .push_message(&mast_doc::SessionMessageEntry {
                    id: format!("row-{i}"),
                    role: mast_doc::MessageRole::User,
                    parts: vec![mast_doc::MessagePart::Text {
                        id: "text".into(),
                        text: "x".repeat(2048),
                    }],
                    created_at: i,
                    device_id: "remote".into(),
                    status: None,
                    continuation_of: None,
                })
                .unwrap();
        }
        host.inner
            .store
            .save_snapshot_with_cursor("persisted-whale", &source.export_snapshot().unwrap(), 0, 2)
            .unwrap();
        drop(source);
        let start = std::time::Instant::now();
        let handle = host.open("persisted-whale").unwrap();
        let rx = handle.watch_messages();
        assert_eq!(rx.borrow().entries.len(), 2000);
        eprintln!("offline whale cold open: {:?}", start.elapsed());
        drop(rx);
        // An unwatched commit clears the mirror; attach still serves local data.
        handle.publish_messages_if_watched();
        let start = std::time::Instant::now();
        assert_eq!(handle.watch_messages().borrow().entries.len(), 2000);
        eprintln!("offline whale rebuilt mirror: {:?}", start.elapsed());
    }

    #[tokio::test]
    async fn transcript_attach_and_unwatched_clear_share_a_critical_section() {
        let (_dir, host) = host();
        let handle = host.open("cached").unwrap();
        handle
            .write_user_message("row", "locally persisted transcript", 0)
            .unwrap();
        let rx = handle.watch_messages();
        assert_eq!(rx.borrow().entries.len(), 1);
        drop(rx);

        // Freeze attach's critical section. An unwatched publisher must not
        // pass its receiver check and clear the mirror while attach owns it.
        let guard = super::lock(&handle.transcript_import);
        let (started_tx, started_rx) = std::sync::mpsc::channel();
        let (done_tx, done_rx) = std::sync::mpsc::channel();
        let worker_handle = handle.clone();
        let worker = std::thread::spawn(move || {
            started_tx.send(()).unwrap();
            worker_handle.publish_messages_if_watched();
            done_tx.send(()).unwrap();
        });
        started_rx.recv().unwrap();
        let result = done_rx.recv_timeout(std::time::Duration::from_millis(100));
        // Simulate the subscription attaching before the worker can inspect it.
        let rx = handle.messages_tx.subscribe();
        drop(guard);
        worker.join().unwrap();
        assert!(
            matches!(result, Err(std::sync::mpsc::RecvTimeoutError::Timeout)),
            "unwatched clear escaped attach's critical section"
        );
        assert_eq!(rx.borrow().entries.len(), 1, "no empty reset after attach");
        drop(rx);
        handle.publish_messages_if_watched();
        assert!(handle.messages_tx.borrow().entries.is_empty());
        assert_eq!(
            handle.watch_messages().borrow().entries.len(),
            1,
            "offline reopen rebuilds from local content"
        );
    }

    #[test]
    fn set_upserts_by_upload_id_and_clear_retires_only_its_entry() {
        let (_dir, host) = host();
        let rx = host.watch_transfers();
        assert!(rx.borrow().is_empty());

        host.transfer_progress_set("u1", "a.png", 0, 1_000);
        host.transfer_progress_set("u2", "b.png", 0, 400);
        host.transfer_progress_set("u1", "a.png", 300, 1_000);
        let snapshot = rx.borrow().clone();
        assert_eq!(snapshot.len(), 2, "upsert must not duplicate u1");
        let u1 = snapshot.iter().find(|t| t.upload_id == "u1").unwrap();
        assert_eq!((u1.done, u1.total), (300, 1_000));

        host.transfer_progress_clear("u1");
        let snapshot = rx.borrow().clone();
        assert_eq!(snapshot.len(), 1, "u2 must survive u1's retirement");
        assert_eq!(snapshot[0].upload_id, "u2");
    }

    #[test]
    fn guard_retires_the_entry_on_every_exit_path() {
        let (_dir, host) = host();
        let rx = host.watch_transfers();
        host.transfer_progress_set("u1", "a.png", 0, 9);
        {
            let _guard = TransferProgressGuard {
                host: &host,
                upload_id: "u1",
            };
            assert_eq!(rx.borrow().len(), 1);
            // An early return / error propagation drops the guard here.
        }
        assert!(
            rx.borrow().is_empty(),
            "a failed attempt must not leave a phantom ring behind"
        );
    }

    #[test]
    fn late_subscriber_sees_current_set_first() {
        let (_dir, host) = host();
        host.transfer_progress_set("u1", "a.png", 750, 1_000);
        // watch_stream's contract: current value first, then changes — a UI
        // attaching mid-transfer must render the ring immediately.
        let rx = host.watch_transfers();
        assert_eq!(rx.borrow().len(), 1);
        assert_eq!(rx.borrow()[0].done, 750);
    }
}

#[allow(clippy::disallowed_methods)]
#[cfg(test)]
mod source_context_tests {
    use super::{DocHost, DocHostConfig};
    use std::process::Command;
    use std::sync::Arc;

    fn git(repo: &std::path::Path, args: &[&str]) {
        let status = Command::new("git")
            .args(args)
            .current_dir(repo)
            .status()
            .expect("git runs");
        assert!(status.success(), "git {args:?} failed");
    }

    #[tokio::test]
    async fn capture_source_context_reads_the_dispatch_checkout() {
        let dir = tempfile::tempdir().expect("tempdir");
        let repo = dir.path().join("repo");
        std::fs::create_dir(&repo).unwrap();
        git(&repo, &["init", "-b", "feature/captured"]);
        git(&repo, &["config", "user.name", "Zeron Test"]);
        git(&repo, &["config", "user.email", "zeron@example.com"]);
        std::fs::write(repo.join("README.md"), "capture\n").unwrap();
        git(&repo, &["add", "README.md"]);
        git(&repo, &["commit", "-m", "capture"]);

        let store =
            Arc::new(mast_sync::DocsStore::open(dir.path().join("docs")).expect("store opens"));
        let host = DocHost::new(
            store,
            DocHostConfig {
                device_id: "device-a".into(),
                default_harness: mast_proto::HarnessId::Mock,
                edge: None,
            },
        );
        host.set_repos(crate::repos::Repos::new(
            &dir.path().join("data"),
            "device-a",
        ));

        let context = host
            .capture_source_context(repo.to_str().unwrap())
            .await
            .expect("source context");
        assert_eq!(context.branch, "feature/captured");
        // The cwd is canonical (macOS temp dirs sit behind /var -> /private/var).
        assert_eq!(context.cwd, repo.canonicalize().unwrap().to_string_lossy());
        assert_eq!(
            context.repo_root,
            repo.canonicalize().unwrap().to_string_lossy()
        );
        assert!(context.head_sha.is_some());
        assert!(!context.checkout_id.is_empty());
    }
}

#[cfg(test)]
mod degrade_grace_tests {
    use super::{DEGRADE_GRACE, DegradeGrace, GraceKey};
    use std::time::{Duration, Instant};

    #[test]
    fn blips_shorter_than_the_grace_never_report() {
        let mut g = DegradeGrace::default();
        let t0 = Instant::now();
        // A 300ms room join: degraded at t0, healthy again shortly after.
        assert!(!g.degraded(GraceKey::Chat("c1"), true, t0));
        assert!(!g.degraded(GraceKey::Chat("c1"), true, t0 + Duration::from_millis(300)));
        assert!(!g.degraded(GraceKey::Chat("c1"), false, t0 + Duration::from_millis(600)));
        // The recovery cleared the timer — a fresh blip starts from zero.
        assert!(!g.degraded(GraceKey::Chat("c1"), true, t0 + Duration::from_secs(10)));
    }

    #[test]
    fn persistent_degradation_reports_after_the_grace_and_clears_instantly() {
        let mut g = DegradeGrace::default();
        let t0 = Instant::now();
        assert!(!g.degraded(GraceKey::Registry, true, t0));
        assert!(!g.degraded(GraceKey::Registry, true, t0 + DEGRADE_GRACE / 2));
        assert!(g.degraded(GraceKey::Registry, true, t0 + DEGRADE_GRACE));
        assert!(g.degraded(GraceKey::Registry, true, t0 + DEGRADE_GRACE * 3));
        // Hide-fast: one healthy sample reports Connected immediately.
        assert!(!g.degraded(GraceKey::Registry, false, t0 + DEGRADE_GRACE * 4));
    }

    #[test]
    fn sources_are_independent_and_closed_chats_are_dropped() {
        let mut g = DegradeGrace::default();
        let t0 = Instant::now();
        assert!(!g.degraded(GraceKey::Chat("gone"), true, t0));
        assert!(!g.degraded(GraceKey::OsPath, true, t0));
        // The chat's doc closes; its timer must not leak.
        g.retain_chats(|id| id != "gone");
        assert!(g.chats.is_empty());
        // OsPath kept its own timer through the retain.
        assert!(g.degraded(GraceKey::OsPath, true, t0 + DEGRADE_GRACE));
    }
}

#[cfg(test)]
mod part_segment_tests {
    use super::encode_part_segment;

    #[test]
    fn hash_and_colon_are_escaped_unreserved_pass_through() {
        assert_eq!(encode_part_segment("m1#c1"), "m1%23c1");
        assert_eq!(encode_part_segment("tool:call_9"), "tool%3Acall_9");
        assert_eq!(encode_part_segment("plain-id_0.diff~"), "plain-id_0.diff~");
    }
}

#[cfg(test)]
mod queued_message_prompt_tests {
    use super::queued_message_prompt;

    const ATTACHMENT_ONLY_PROMPT: &str = "See the attached image(s).";
    const ATTACHMENT_PROMPT_HEADER: &str = "Attached images (local files — open them to view):";

    #[test]
    fn dispatch_adds_the_attachment_transport_to_visible_queue_text() {
        let paths = vec!["/tmp/image.png".to_string()];
        assert_eq!(
            queued_message_prompt("inspect this", &paths),
            format!("inspect this\n\n{ATTACHMENT_PROMPT_HEADER}\n- /tmp/image.png")
        );
    }

    #[test]
    fn legacy_expanded_rows_are_not_expanded_twice() {
        let paths = vec!["/tmp/image.png".to_string()];
        let legacy = format!("inspect this\n\n{ATTACHMENT_PROMPT_HEADER}\n- /tmp/image.png");
        assert_eq!(queued_message_prompt(&legacy, &paths), legacy);
    }

    #[test]
    fn attachment_only_rows_get_a_non_empty_prompt_body() {
        let paths = vec!["/tmp/image.png".to_string()];
        assert_eq!(
            queued_message_prompt("", &paths),
            format!("{ATTACHMENT_ONLY_PROMPT}\n\n{ATTACHMENT_PROMPT_HEADER}\n- /tmp/image.png")
        );
    }
}

/// Per-chat background task: reacts to doc changes (local commits and remote imports)
/// by re-publishing the transcript watch, draining commands, and debouncing snapshots.
/// Holds only a weak handle so a dropped host tears the task down.
async fn chat_task(host: DocHost, weak: Weak<ChatDocHandle>, mut changed_rx: watch::Receiver<u64>) {
    // Initial pass: the snapshot may already carry pending commands. The
    // mirror stays lazy — it materializes on the first watch attach.
    {
        let Some(handle) = weak.upgrade() else { return };
        host.drain_commands(&handle).await;
        host.drain_queue(&handle).await;
    }
    let mut save_deadline: Option<tokio::time::Instant> = None;
    loop {
        let sleep_until = save_deadline.unwrap_or_else(tokio::time::Instant::now);
        tokio::select! {
            changed = changed_rx.changed() => {
                if changed.is_err() {
                    break; // doc handle (and its change sender) is gone
                }
                let Some(handle) = weak.upgrade() else { break };
                let publishing = handle.clone();
                let _ = tokio::task::spawn_blocking(move || {
                    publishing.publish_messages_if_watched();
                    publishing.publish_queue();
                    publishing.publish_rejected_sends();
                }).await;
                host.drain_commands(&handle).await;
                host.drain_queue(&handle).await;
                if save_deadline.is_none() {
                    save_deadline = Some(
                        tokio::time::Instant::now()
                            + std::time::Duration::from_millis(SNAPSHOT_DEBOUNCE_MS),
                    );
                }
            }
            _ = tokio::time::sleep_until(sleep_until), if save_deadline.is_some() => {
                save_deadline = None;
                let Some(handle) = weak.upgrade() else { break };
                // chat2 has its own coalescing blocking-pool persister. The
                // legacy worker must not duplicate every scheduled export.
                if handle.persistence.is_none() { host.save_snapshot(&handle); }
                // chat2 host duties ride the same quiesce tick (C3):
                // threshold checkpoints + the tail sidecar publish.
                host.chat2_maintenance(&handle).await;
                // Post-quiesce eviction pass: sizes just refreshed.
                host.evict_over_budget();
            }
        }
    }
}

#[cfg(test)]
mod publication_eviction_tests {
    use super::*;

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn lru_eviction_replays_unacknowledged_updates_after_reopen() {
        let dir = tempfile::tempdir().unwrap();
        let store = Arc::new(DocsStore::open(dir.path()).unwrap());
        let host = DocHost::new(
            store.clone(),
            DocHostConfig {
                device_id: "writer".into(),
                default_harness: HarnessId::Codex,
                edge: Some(EdgeConfig::with_static_token("http://127.0.0.1:1", "test")),
            },
        );
        let handle = host.open("evicted").unwrap();
        handle
            .doc
            .doc()
            .get_text("body")
            .insert(0, "unacknowledged cleanup")
            .unwrap();
        handle.doc.doc().commit();
        tokio::time::timeout(std::time::Duration::from_secs(5), async {
            while lock(&handle.chat2).is_none() {
                tokio::time::sleep(std::time::Duration::from_millis(10)).await;
            }
        })
        .await
        .unwrap();
        assert!(lock(&handle.chat2).as_ref().unwrap().stats().pending_pushes > 0);
        for i in 0..WARM_DOC_CAP {
            host.open(&format!("other-{i}")).unwrap();
        }
        handle
            .last_access
            .store(now_ms() - 2 * EVICT_MIN_IDLE_MS, Ordering::Relaxed);
        assert!(
            !host.pinned(&handle),
            "durably queued ops need not retain the whole doc in memory"
        );
        host.evict_over_budget();
        assert!(!lock(&host.inner.handles).contains_key("evicted"));
        drop(handle);
        let before = store.pending_chat_updates("evicted").unwrap();
        let reopened = host.open("evicted").unwrap();
        assert_eq!(
            reopened.doc.doc().get_text("body").to_string(),
            "unacknowledged cleanup"
        );
        assert_eq!(store.pending_chat_updates("evicted").unwrap(), before);
        drop(reopened);
        host.shutdown_workers().await;
    }
}

/// Bug daf1a2fd: the engine held every transcript it had looked at.
#[cfg(test)]
mod resident_doc_tests {
    use super::*;

    fn host(dir: &std::path::Path) -> DocHost {
        DocHost::new(
            Arc::new(DocsStore::open(dir).unwrap()),
            DocHostConfig { device_id: "writer".into(), default_harness: HarnessId::Codex, edge: None },
        )
    }

    /// The wake evaluator asks whether a coordinator's queue holds anything for every
    /// coordinator it looks at. Answering reads the snapshot and leaves no doc open.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn queue_peek_reads_the_snapshot_without_opening_the_doc() {
        let dir = tempfile::tempdir().unwrap();
        let first = host(dir.path());
        let queued = first.open("queued").unwrap();
        let empty = first.open("empty").unwrap();
        queued.doc.push_queued(&QueuedMessage::new("row", "hello", "writer")).unwrap();
        assert!(first.peek_queue_nonempty("queued"), "an open handle answers directly");
        assert!(!first.peek_queue_nonempty("empty"));
        first.save_snapshot(&queued);
        first.save_snapshot(&empty);
        first.shutdown_workers().await;
        drop((queued, empty, first));

        let second = host(dir.path());
        assert!(second.peek_queue_nonempty("queued"));
        assert!(!second.peek_queue_nonempty("empty"));
        assert!(!second.peek_queue_nonempty("missing"));
        assert!(lock(&second.inner.handles).is_empty(), "a peek must not cache a doc");
        second.shutdown_workers().await;
    }

    /// The first peek of a closed doc decodes its snapshot and caches the bit; later peeks
    /// read the bit until the snapshot changes, then decode again.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn the_queue_bit_is_cached_until_the_snapshot_changes() {
        let dir = tempfile::tempdir().unwrap();
        let first = host(dir.path());
        let queued = first.open("chat").unwrap();
        queued.doc.push_queued(&QueuedMessage::new("row", "hello", "writer")).unwrap();
        first.save_snapshot(&queued);
        first.shutdown_workers().await;
        drop((queued, first));

        let host = host(dir.path());
        assert_eq!(host.cached_queue_nonempty("chat"), None, "nothing cached before the first peek");
        assert!(host.peek_queue_nonempty("chat"));
        assert_eq!(host.cached_queue_nonempty("chat"), Some(true), "the bit is cached");

        // Another writer replaces the snapshot with one whose queue is empty.
        let replacement = SessionDoc::init("chat").unwrap();
        replacement.push_queued(&QueuedMessage::new("other", "hi", "writer")).unwrap();
        replacement.remove_queued("other").unwrap();
        host.inner.store.save_snapshot("chat", &replacement.export_snapshot().unwrap()).unwrap();
        assert_eq!(host.cached_queue_nonempty("chat"), None, "a changed snapshot drops the bit");
        assert!(!host.peek_queue_nonempty("chat"));
        assert_eq!(host.cached_queue_nonempty("chat"), Some(false));
        assert!(lock(&host.inner.handles).is_empty(), "peeks never open the doc");
        host.shutdown_workers().await;
    }

    /// Eviction takes the handle out of the map before its final save. A peek in that gap
    /// reads the evicting handle, not the older snapshot, and the save leaves the bit cached.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_peek_during_eviction_reads_the_evicting_handle() {
        let dir = tempfile::tempdir().unwrap();
        let host = host(dir.path());
        let handle = host.open("chat").unwrap();
        host.save_snapshot(&handle);
        handle.doc.push_queued(&QueuedMessage::new("row", "hello", "writer")).unwrap();

        // The state between `evict_over_budget` removing the handle and saving it.
        let taken = lock(&host.inner.handles).remove("chat").unwrap();
        lock(&host.inner.evicting).insert("chat".into(), taken.clone());
        assert!(host.peek_queue_nonempty("chat"), "the unsaved queued row is seen");
        lock(&host.inner.evicting).remove("chat");
        assert!(!host.peek_queue_nonempty("chat"), "without it the old snapshot reads empty");
        lock(&host.inner.handles).insert("chat".into(), taken);
        drop(handle);

        // A real eviction saves, caches the bit and clears its in-flight entry.
        for i in 0..WARM_DOC_CAP {
            host.open(&format!("other-{i}")).unwrap();
        }
        for handle in lock(&host.inner.handles).values() {
            handle.last_access.store(now_ms() - 2 * EVICT_MIN_IDLE_MS, Ordering::Relaxed);
        }
        lock(&host.inner.handles)["chat"].last_access.store(now_ms() - 3 * EVICT_MIN_IDLE_MS, Ordering::Relaxed);
        host.evict_over_budget();
        assert!(!host.is_open("chat"), "the oldest doc is evicted");
        assert!(lock(&host.inner.evicting).is_empty());
        assert_eq!(host.cached_queue_nonempty("chat"), Some(true), "eviction caches the saved bit");
        host.shutdown_workers().await;
    }

    /// Cost of one wake check per chat on a copy of a real profile (bug daf1a2fd review):
    /// `MAST_QUEUE_PEEK_BENCH_DIR` names a data dir holding a copied `docs.sqlite3`.
    /// Times a full snapshot decode (the first fix, on every check; v0.3.7's `open` paid it
    /// once per doc and then kept the doc) and the cached bit (this fix, after the first
    /// check). Ignored: it needs the copy.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    #[ignore]
    async fn queue_check_cost_on_a_profile_copy() {
        let Some(dir) = std::env::var_os("MAST_QUEUE_PEEK_BENCH_DIR") else { return };
        let dir = std::path::PathBuf::from(dir);
        let ids: Vec<String> = {
            let conn = rusqlite::Connection::open(dir.join("docs.sqlite3")).unwrap();
            let mut stmt = conn
                .prepare("SELECT doc_id FROM snapshots WHERE length(doc_id) = 32 AND doc_id NOT GLOB '*[^0-9a-f]*'")
                .unwrap();
            stmt.query_map([], |row| row.get(0)).unwrap().map(Result::unwrap).collect()
        };
        let host = host(&dir);
        let time = |label: &str, ids: &[String], f: &dyn Fn(&str)| {
            let mut each: Vec<u128> = ids
                .iter()
                .map(|id| {
                    let start = std::time::Instant::now();
                    f(id);
                    start.elapsed().as_micros()
                })
                .collect();
            each.sort_unstable();
            let pick = |q: f64| each[((each.len() - 1) as f64 * q) as usize];
            eprintln!(
                "{label}: {} chats, total {} ms, p50 {} us, p99 {} us, max {} us",
                each.len(),
                each.iter().sum::<u128>() / 1000,
                pick(0.5),
                pick(0.99),
                each.last().unwrap()
            );
        };
        time("decode every check (8544855eb)", &ids, &|id| {
            host.decode_queue_nonempty(id);
        });
        time("first check, decode and cache", &ids, &|id| {
            host.peek_queue_nonempty(id);
        });
        time("later checks, cached bit", &ids, &|id| {
            assert!(host.cached_queue_nonempty(id).is_some());
        });
        host.shutdown_workers().await;
    }

    /// Docs opened in a burst and then left alone are evicted by the idle sweep, without
    /// waiting for another open to run the LRU.
    #[tokio::test(flavor = "current_thread", start_paused = true)]
    async fn idle_sweep_evicts_docs_left_over_from_a_burst() {
        let dir = tempfile::tempdir().unwrap();
        let host = host(dir.path());
        let burst = WARM_DOC_CAP + 4;
        for i in 0..burst {
            host.open(&format!("chat-{i}")).unwrap();
        }
        assert_eq!(lock(&host.inner.handles).len(), burst, "fresh docs are never evicted");
        for handle in lock(&host.inner.handles).values() {
            handle.last_access.store(now_ms() - 2 * EVICT_MIN_IDLE_MS, Ordering::Relaxed);
        }
        host.spawn_lru_sweep();
        tokio::time::timeout(std::time::Duration::from_millis(10 * EVICT_MIN_IDLE_MS as u64), async {
            while lock(&host.inner.handles).len() > WARM_DOC_CAP {
                tokio::time::sleep(std::time::Duration::from_secs(1)).await;
            }
        })
        .await
        .expect("the sweep trims the warm set to the cap");
        host.shutdown_workers().await;
    }
}

#[cfg(test)]
mod held_release_decision_tests {
    use super::*;

    /// A held note, written straight to the queue: `hold_message` needs a workspace to follow
    /// hand-offs, which these document-level tests do not wire.
    fn held_row(id: &str, text: &str) -> QueuedMessage {
        let mut row = QueuedMessage::new(id, text, "writer");
        row.delivery_gate = Some(QueueDeliveryGate::HeldUntilWork { since_ms: now_ms() });
        row.source_chat_id = Some("mgr".into());
        row
    }

    fn host(dir: &std::path::Path) -> DocHost {
        DocHost::new(
            Arc::new(DocsStore::open(dir).unwrap()),
            DocHostConfig { device_id: "writer".into(), default_harness: HarnessId::Codex, edge: None },
        )
    }

    /// H21, including across a restart: a wake or context row Mast queued never releases held
    /// rows, whatever its text says, and neither does a row written before the durable record
    /// existed. A person's own queued message does. The decision is read from the document, so
    /// it holds for rows queued before the restart.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn only_a_persons_queued_message_releases_held_notes_before_and_after_a_restart() {
        let dir = tempfile::tempdir().unwrap();
        let text = "2 build jobs finished";
        let first = host(dir.path());
        let before = first.open("chat").unwrap();
        first.queue_build_job_wake("chat", text, "build-wake-row").unwrap();
        first.queue_event_message("chat", text, "event-row").unwrap();
        first.queue_context_message("chat", "context-row", text).unwrap();
        before.doc.push_queued(&QueuedMessage::new("legacy-row", text, "writer")).unwrap();
        let typed = first.queue_message("chat", "typed", Vec::new()).unwrap();
        before.doc.push_queued(&held_row("held-one", "keep tests small")).unwrap();
        first.shutdown_workers().await;
        drop(before);
        drop(first);

        let second = host(dir.path());
        let handle = second.open("chat").unwrap();
        for id in ["build-wake-row", "event-row", "context-row", "legacy-row"] {
            let claimed = second.claim_release_rows(&handle, None, None, Some(id), Some(text), true);
            assert!(claimed.is_empty(), "{id} must not release held rows after a restart");
        }
        let claimed = second.claim_release_rows(&handle, None, None, Some(&typed), Some("typed"), true);
        assert_eq!(claimed.iter().map(|row| row.id.as_str()).collect::<Vec<_>>(), ["held-one"]);
        second.shutdown_workers().await;
    }

    /// A revival Run replays the last user prompt after a restart or a Resume. When a prefix-less
    /// build wake started that turn, the replayed text has no system prefix, so only the command
    /// id can tell it from new work: it releases and folds nothing, while the same text under an
    /// ordinary command id does release the held note.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_revival_after_restart_does_not_release_held_notes() {
        let dir = tempfile::tempdir().unwrap();
        let wake_text = "2 build jobs finished";
        let first = host(dir.path());
        let before = first.open("chat").unwrap();
        before.doc.push_queued(&held_row("held-one", "keep tests small")).unwrap();
        first.shutdown_workers().await;
        drop(before);
        drop(first);

        let second = host(dir.path());
        let handle = second.open("chat").unwrap();
        let command = |id: &str| SessionCommandEntry {
            id: id.into(),
            payload: SessionCommandPayload::Run {
                request: mast_proto::RunRequest {
                    origin: Default::default(),
                    scheduled_task: None,
                    scheduled_notion_writes: None,
                    approval_rules: false,
                    prompt: wake_text.into(),
                    harness: None,
                    model: None,
                    reasoning: None,
                    model_options: Default::default(),
                    cwd: "/tmp".into(),
                    sandbox: mast_proto::SandboxLevel::WorkspaceWrite,
                    auto_approve: false,
                    attachments: Vec::new(),
                    worktree: None,
                    resume: None,
                    fork_from: None,
                    instructions: None,
                },
                message_id: "replayed-user".into(),
            },
            issued_by: "writer".into(),
            issued_at: now_ms(),
            based_on: None,
            expires_at: None,
            status: SessionCommandStatus::Pending,
            resolution: None,
            source_chat_id: None,
        };
        let revival = command(&format!("{REVIVAL_COMMAND_PREFIX}{}", mast_proto::derive_id("chat:replayed-user:1", "provider-revival")));
        assert!(second.claim_foldable_rows(&handle, &revival).is_empty());
        assert_eq!(handle.doc.read_queue().unwrap().len(), 1, "the held note stays queued");

        let claimed = second.claim_foldable_rows(&handle, &command("ordinary-command"));
        assert_eq!(claimed.iter().map(|row| row.id.as_str()).collect::<Vec<_>>(), ["held-one"]);
        second.shutdown_workers().await;
    }
}

/// How a changed directive list reaches a live chat (IS-T2).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum DirectiveDelivery {
    /// A new instruction revision, replaced at the turn boundary.
    InPlace,
    /// A "directive update" system message: the host cannot read envelope
    /// version 2, or the harness cannot replace instructions without a fresh
    /// session.
    Message,
}

fn directive_delivery(
    host_reads_directive_envelope: bool,
    harness: HarnessId,
    strategy: Option<mast_harness::InstructionReplaceStrategy>,
) -> DirectiveDelivery {
    // Only a harness that declares in-place replacement takes a revision. A
    // harness that compacts or starts fresh, or declares nothing, gets the
    // message; the mock stands in for the in-place harness in tests.
    let in_place = strategy == Some(mast_harness::InstructionReplaceStrategy::RespawnResume)
        || harness == HarnessId::Mock;
    if host_reads_directive_envelope && in_place {
        DirectiveDelivery::InPlace
    } else {
        DirectiveDelivery::Message
    }
}

#[cfg(test)]
mod directive_delivery_tests {
    use super::*;
    use mast_harness::InstructionReplaceStrategy::{CompactSwap, FreshSession, RespawnResume};

    #[test]
    fn only_a_host_that_reads_version_2_and_an_in_place_harness_get_a_revision() {
        let claude = HarnessId::ClaudeCode;
        assert_eq!(directive_delivery(true, claude, Some(RespawnResume)), DirectiveDelivery::InPlace);
        // The mock stands in for an in-place harness.
        assert_eq!(directive_delivery(true, HarnessId::Mock, None), DirectiveDelivery::InPlace);
        // Codex and Cursor never take a forced context reset for a directive,
        // and a compacting harness would summarize the conversation.
        assert_eq!(directive_delivery(true, HarnessId::Codex, Some(FreshSession)), DirectiveDelivery::Message);
        assert_eq!(directive_delivery(true, claude, Some(CompactSwap)), DirectiveDelivery::Message);
        // A harness that declares nothing has no instruction delivery to refresh.
        assert_eq!(directive_delivery(true, HarnessId::Pi, None), DirectiveDelivery::Message);
        // An old-host peer stays on version 1 and gets the text.
        assert_eq!(directive_delivery(false, claude, Some(RespawnResume)), DirectiveDelivery::Message);
        assert_eq!(directive_delivery(false, HarnessId::Codex, Some(FreshSession)), DirectiveDelivery::Message);
    }
}
