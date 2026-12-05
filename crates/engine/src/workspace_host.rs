//! WorkspaceHost — owns the per-user workspace **registry** (docs/
//! registry-sync.md; replaces the Loro workspace doc after the 2026-07/08
//! wedge incidents): local snapshot persistence, edge room sync
//! (`/registry/{orgId}/ws` → room `reg1/{orgId}/{userId}`, offline-tolerant —
//! spaces/sessions are private to their owner, never org-visible), the device
//! registry row for THIS device, and the typed watch channels the
//! WatchChats/WatchDevices/WatchSessions/WatchSidebarPreferences RPC streams
//! are fed from.
//!
//! Writer discipline (kept from the doc schema): this host writes its own device row,
//! its own session-status rows, and rows for chats it hosts; renames/archives are LWW
//! sets accepted from any device (the Mutate surface).
//!
//! Liveness: `lastSeenAt` is a row write on boot/shutdown ONLY — the periodic 15s
//! heartbeat rides the room's presence frames (memory-only on the DO), so staying
//! online never grows server state.
//!
//! Migration: first boot after the update finds no `registry1` snapshot, reads
//! the legacy `workspace2` Loro snapshot, and seeds the registry from it as
//! pending upserts (historical HLCs — live writes always win). The overlay
//! serves the full sidebar before any server contact; the old `ws4` rooms are
//! simply never joined again. The legacy snapshot is kept for rollback.

use std::collections::BTreeMap;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError, Weak};

use chrono::Utc;
use tokio::sync::watch;

use mast_doc::approval_ledger::{ApprovalLedger, approval_ledger_row_id};
use mast_doc::{DeletedSpace, REGISTRY_DOC_ID, RegistryDoc, WorkspaceDoc};
use mast_proto::{
    Chat, ChatConfig, ChatLinkSource, ChatPrLink, Device, Session, SidebarPreferencesState, Space,
};
use mast_sync::{DocsStore, RegistryClient, RegistryTuning};

use crate::doc_host::EdgeConfig;
use crate::http_error::describe_http_error;
use crate::{EngineError, now_ms};

const LOCAL_APPROVAL_LEDGER_ID: &str = "local-approval-ledger1";

struct LocalApprovalHistory {
    ledger: ApprovalLedger,
    pending_save: bool,
}

pub struct ApprovalLedgerInput<'a> {
    pub chat_id: &'a str,
    pub request_id: &'a str,
    pub command: &'a str,
    pub cwd: Option<&'a str>,
    pub harness: String,
    pub source: mast_proto::LedgerSource,
    pub decided: Option<(mast_proto::LedgerDecision, mast_proto::LedgerDecider, Option<String>)>,
}

fn redact_ledger_text(text: &str, limit: usize) -> String {
    mast_harness::redact::redact_secrets(text).chars().take(limit).collect()
}

fn chat_item_title(title: Option<&str>) -> String {
    title
        .map(str::trim)
        .filter(|title| !title.is_empty())
        .unwrap_or("New chat")
        .chars()
        .take(mast_proto::work_outline::limits::MAX_TITLE_CHARS)
        .collect()
}

/// Redact legacy reports at the cross-Space response boundary.
pub(crate) fn foreign_friction_view(report: &mast_proto::FrictionReport, space_name: &str) -> serde_json::Value {
    let mut value = mast_proto::foreign_friction_view(report, space_name);
    value["summary"] = serde_json::json!(mast_harness::redact::redact_secrets(&report.summary));
    value["whatHappened"] = serde_json::json!(mast_harness::redact::redact_secrets(&report.what_happened));
    value
}

/// Legacy Loro workspace snapshot row — now only read once, as the migration
/// source for the registry seed. Kept on disk for rollback.
pub const WORKSPACE_DOC_ID: &str = "workspace2";
/// Legacy (pre-spaces) snapshot row — best-effort deleted on open.
const LEGACY_WORKSPACE_DOC_ID: &str = "workspace";
/// Org used when none is configured (matches the edge's dev-mode `user@org` bearers).
pub const DEFAULT_ORG_ID: &str = "dev-org";
/// User used when none is configured (dev mode without a bearer).
pub const DEFAULT_USER_ID: &str = "dev-user";
/// Presence beat cadence.
const PRESENCE_INTERVAL_MS: u64 = 15_000;
/// Dial-gate thresholds (`peer_liveness`): a device is judged `Dark` — dials
/// parked with zero network traffic — only on POSITIVE evidence: our registry
/// room joined and warm past the warm-up window, and the device's freshest
/// known heartbeat (live map ∪ session cache ∪ durable row) older than the
/// dark window. m1-laptop shape: offline 6 days, yet hot-dialed in 3-dial
/// bursts every ~60s for the life of the app.
const DIAL_GATE_WARMUP_MS: i64 = 60_000;
const DIAL_GATE_DARK_MS: i64 = 5 * 60_000;

/// A presence heartbeat younger than this marks the device alive (3 missed
/// beats = offline). Also the "peer is reachable" signal that clears the
/// peer-dial cooldown.
const PRESENCE_FRESH_MS: i64 = 45_000;
/// Relay-status probe cadence. Presence heartbeats ride the registry room, so
/// any registry pathology (or our own room connection being down) silently
/// starves them — and every device looks offline while its relay works fine.
/// Before believing "offline", ask the device's DeviceRoom
/// (`GET /device/{id}/status` → `hostConnected`), which tracks the host socket
/// authoritatively and shares no machinery with the registry room. Probes only
/// run for devices whose heartbeat is stale, so the steady state (healthy
/// room, fresh beats) sends no extra traffic.
const RELAY_PROBE_INTERVAL_MS: u64 = 30_000;
/// Per-request timeout for a relay-status probe.
const RELAY_PROBE_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(5);
/// When the background task writes the registry snapshot after changes (see
/// [`SaveCoalescer`]). The snapshot is the whole registry (tens of MB on a
/// long-lived profile), and session freshness touches alone change it every
/// second or so, so saving 1 s after each change rewrote it nonstop. Paths
/// that must be durable before they return (hand-offs, standing-role starts,
/// scheduled follow-ups, shutdown) call `persist_registry_now`/`flush` and
/// don't wait for this schedule.
const SNAPSHOT_SAVE_TIMING: SaveTiming = SaveTiming {
    quiet: std::time::Duration::from_secs(5),
    min_gap: std::time::Duration::from_secs(15),
    max_delay: std::time::Duration::from_secs(30),
};

/// The pre-coalescing schedule (save 1 s after the first unsaved change), for
/// ui-driver scenarios that wait on a background save.
#[cfg(feature = "ui-driver-hooks")]
const DRIVER_SAVE_TIMING: SaveTiming = SaveTiming {
    quiet: std::time::Duration::from_secs(1),
    min_gap: std::time::Duration::ZERO,
    max_delay: std::time::Duration::from_secs(1),
};

/// See [`SaveCoalescer`].
#[derive(Debug, Clone, Copy)]
struct SaveTiming {
    /// Save once changes have been quiet this long...
    quiet: std::time::Duration,
    /// ...but no sooner than this after the previous save ends...
    min_gap: std::time::Duration,
    /// ...and never later than this after the first unsaved change. This is
    /// the crash-loss window for changes that took the background path.
    max_delay: std::time::Duration,
}

/// The background save schedule. A change marks the registry dirty; the save
/// is due at `min(max(last_change + quiet, last_save + min_gap),
/// first_unsaved_change + max_delay)`. A steady stream of small changes
/// therefore saves once per `max_delay`, and an isolated change saves after
/// `quiet` (or `min_gap` after the previous save).
#[derive(Debug, Default)]
struct SaveCoalescer {
    first_dirty: Option<tokio::time::Instant>,
    last_change: Option<tokio::time::Instant>,
    last_save: Option<tokio::time::Instant>,
}

impl SaveCoalescer {
    fn changed(&mut self, now: tokio::time::Instant) {
        self.first_dirty.get_or_insert(now);
        self.last_change = Some(now);
    }

    fn due(&self, timing: SaveTiming) -> Option<tokio::time::Instant> {
        let first = self.first_dirty?;
        let last = self.last_change.unwrap_or(first);
        let mut at = last + timing.quiet;
        if let Some(saved) = self.last_save {
            at = at.max(saved + timing.min_gap);
        }
        Some(at.min(first + timing.max_delay))
    }

    /// A save is starting: changes from now on need another one.
    fn saving(&mut self) {
        self.first_dirty = None;
        self.last_change = None;
    }

    fn saved(&mut self, now: tokio::time::Instant) {
        self.last_save = Some(now);
    }
}

#[derive(Debug, Default)]
struct SnapshotStats {
    written: std::sync::atomic::AtomicU64,
    skipped: std::sync::atomic::AtomicU64,
    /// Test hook: the next save signals the first channel after encoding and
    /// waits on the second before writing.
    #[cfg(test)]
    write_gate: Mutex<Option<(std::sync::mpsc::SyncSender<()>, std::sync::mpsc::Receiver<()>)>>,
}
/// Initial-join retry backoff (base, cap). A first registry-room join that
/// fails must not strand the device offline until an app restart — retry until
/// it lands. Jittered so N devices restarting together don't resynchronize
/// their retries into a thundering herd on the cold DO.
pub(crate) const JOIN_RETRY_BASE: std::time::Duration = std::time::Duration::from_millis(500);
/// 16s, matching the room clients' BACKOFF_CAP: the cap only bounds the dark
/// window when every event wake (online bus, system wake, token change)
/// missed, so it trades a few extra dials/minute for a tighter worst case.
pub(crate) const JOIN_RETRY_CAP: std::time::Duration = std::time::Duration::from_secs(16);

pub(crate) async fn token_changed(changes: &mut Option<tokio::sync::watch::Receiver<u64>>) {
    match changes {
        Some(changes) => {
            let _ = changes.changed().await;
        }
        None => std::future::pending::<()>().await,
    }
}

async fn token_revoked(token: &Option<Arc<dyn mast_rpc::TokenSource>>) -> bool {
    match token {
        Some(token) => matches!(token.token().await, Err(mast_rpc::TokenError::SignedOut)),
        // Fixed test/dev URLs have no revocable credential source.
        None => false,
    }
}

/// Quiet-probe cadence for the registry room: fixed at 15 minutes. One room
/// per engine, so the fixed cadence costs ~100 DO wakes/day total, and the
/// probe is deadline-checked — a mute room is detected within
/// probe cadence + 10s instead of hours (2026-08-04 deaf-socket lesson).
const REGISTRY_PROBE_QUIET: std::time::Duration = std::time::Duration::from_secs(900);
/// Deaf-socket escalation: live peer presence dark this long after the
/// tripwire probe → redial on a fresh socket (see `check_presence_deafness`).
const PRESENCE_DEAF_REDIAL_MS: i64 = 60_000;

/// State for the presence deafness tripwire. Presence heartbeats ride the
/// SAME socket and the same DO broadcast fan-out as row updates, so "peers I
/// was seeing live via this room all went dark at once" is a *delivery*
/// signal, and it is bounded (~45-60s) at zero server cost — every device
/// already heartbeats each 15s. The monotonic seen-cache and the relay
/// status probe deliberately keep devices *fresh-looking* through other
/// paths; they must never feed this tripwire (they'd mask exactly the
/// failure it exists to catch — 2026-08-04 deaf-socket incident).
#[derive(Default)]
struct PresenceWatch {
    /// Armed once at least one OTHER device has been seen live via the
    /// room's presence map this session.
    armed: bool,
    /// Epoch ms when live peers first all went dark (0 = not dark).
    dark_since_ms: i64,
    /// The cheap first response (probe) already fired.
    probed: bool,
}

/// Cheap decorrelation jitter (0–500ms) without pulling in a rng — derived from
/// the sub-nanosecond wall clock. Mirrors the device relay's `jitter()`.
pub(crate) fn join_retry_jitter() -> std::time::Duration {
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.subsec_nanos())
        .unwrap_or(0);
    std::time::Duration::from_millis(u64::from(nanos) % 500)
}

/// Durable PR/ticket links (ticket 0xx): which slot a
/// [`WorkspaceHost::set_chat_link`] write targets.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ChatLinkKind {
    Pr,
    Ticket,
}

#[derive(Debug, Clone)]
pub struct WorkspaceHostConfig {
    pub device_id: String,
    /// Human name for this device's registry row (hostname by default).
    pub device_name: String,
    /// `std::env::consts::OS`-style platform string.
    pub platform: String,
    pub org_id: String,
    /// The signed-in user — registries are per-user (`reg1/{orgId}/{userId}`):
    /// spaces/sessions are private to their owner, never org-visible.
    pub user_id: String,
    /// When present, the host joins `/registry/{orgId}/ws`. `None` = fully offline
    /// (local snapshots only; the registry still drives everything device-side).
    pub edge: Option<EdgeConfig>,
}

#[derive(Default)]
struct PublishedGenerations {
    chats: Option<u64>,
    sessions: Option<u64>,
    spaces: Option<u64>,
    pr_prompt_migration: Option<(u64, u64)>,
}

struct WorkspaceHostInner {
    /// Which chats are Leads a paired Manager started here (they hold no
    /// standing-role row: their item lives in the Manager's registry).
    peer_leads: std::sync::OnceLock<Arc<dyn crate::peer_link::RemoteReportSink>>,
    approval_ledger: Option<Mutex<LocalApprovalHistory>>,
    store: Arc<DocsStore>,
    config: WorkspaceHostConfig,
    reg: Arc<Mutex<RegistryDoc>>,
    chats_tx: watch::Sender<Vec<Chat>>,
    /// Runs before a locally archived chat is restored, while it is still archived.
    #[allow(clippy::type_complexity)] // inline type kept as is; an alias only adds churn
    before_chat_unarchive: Mutex<Option<Arc<dyn Fn(&str) -> Result<(), String> + Send + Sync>>>,
    /// Test hook: runs at the start of `ensure_chat_work_item` to simulate per-workspace assignment failure.
    #[allow(clippy::type_complexity)] // inline type kept as is; an alias only adds churn
    before_ensure_chat_work_item: Mutex<Option<Arc<dyn Fn(&str) -> Result<(), String> + Send + Sync>>>,
    chat_archive_transition: Mutex<()>,
    devices_tx: watch::Sender<Vec<Device>>,
    sessions_tx: watch::Sender<Vec<Session>>,
    spaces_tx: watch::Sender<Vec<Space>>,
    /// Registry generations of the chat/session/space rows last published,
    /// so `publish_lists` re-reads only the kinds that changed.
    published_generations: Mutex<PublishedGenerations>,
    /// Held across a publish's read and send. Without it, a publish that read
    /// first could send after one that read later, leaving the lists on the
    /// older rows with the newer generation recorded as published.
    publish_lock: Mutex<()>,
    sidebar_preferences_tx: watch::Sender<SidebarPreferencesState>,
    #[cfg(feature = "ui-driver-hooks")]
    writer_cancel: tokio_util::sync::CancellationToken,
    #[cfg(feature = "ui-driver-hooks")]
    writer_task: tokio::sync::Mutex<Option<tokio::task::JoinHandle<()>>>,
    room: Mutex<Option<Arc<RegistryClient>>>,
    /// Bumped on every registry change (local mutation or applied server
    /// frame) — drives republish + the snapshot debounce in `workspace_task`.
    changed_tx: watch::Sender<u64>,
    /// Freshest presence heartbeat (ms) we have EVER observed per device. The
    /// room's presence map forgets entries after its 30s TTL and starts empty
    /// on a (re)join, so without this cache a receive-side hiccup snaps a
    /// device's overlay back to its boot-time row `lastSeenAt` — an instant
    /// (and false) "offline" badge for a host that beat 20s ago.
    presence_seen: Mutex<std::collections::HashMap<String, i64>>,
    /// Called with a device id whenever its presence heartbeat proves it alive —
    /// wired to `LinkCache::reset_cooldown` so a peer that comes back is dialed
    /// immediately instead of waiting out the failure backoff.
    peer_alive: Mutex<Option<PeerAliveHook>>,
    /// Deaf-socket tripwire state — see `check_presence_deafness`.
    presence_watch: Mutex<PresenceWatch>,
    /// Epoch ms of the registry room's most recent (re)join — the dial gate's
    /// warm-up clock (`peer_liveness`): a just-joined room hasn't heard
    /// anyone's heartbeat yet, and that silence must not read as "offline".
    room_joined_at: std::sync::atomic::AtomicI64,
    /// Work Outline replay-ledger keys whose registry write is not yet in a
    /// durable snapshot; claimed together with the next snapshot save.
    /// Lock order: `reg` before this.
    pending_ledger_marks: Mutex<Vec<String>>,
    /// Serializes snapshot saves, so an older snapshot never overwrites a
    /// newer one, while the disk write itself runs outside the `reg` lock.
    /// Holds the persist mark of the snapshot last written to disk. Lock
    /// order: this before `reg`.
    saved: Mutex<Option<mast_doc::PersistMark>>,
    /// Registry snapshot saves written and skipped as unchanged, for tests
    /// and diagnostics.
    snapshot_stats: SnapshotStats,
    /// The doc debt ledger the completion gate reads (set once at engine assembly).
    doc_debt: Mutex<Option<Arc<crate::living_docs::LivingDocStore>>>,
    /// The approval rules `propose_approval_rule` proposed on this device; Accept checks it.
    approval_proposals: crate::approval_proposals::ProposalLedger,
    /// No registry server will ever ack this replica's writes (no edge is
    /// configured and no test room is attached): the local table is the
    /// whole truth, so local writes settle into it instead of queueing
    /// forever (see `RegistryDoc::settle_pending_locally`).
    local_authority: std::sync::atomic::AtomicBool,
    /// Whether briefing rows may be written (`briefing-v1` advertised; see
    /// [`BRIEFING_NOT_ENABLED`]).
    briefing_writes: std::sync::atomic::AtomicBool,
    /// Test hook: `reparent_chat_children` fails while set.
    fail_reparent: std::sync::atomic::AtomicBool,
    /// `(chats generation, fingerprint)` of the last artifact question
    /// chat fingerprint: rehashed only when the chats kind moved.
    artifact_chat_fingerprint: Mutex<Option<(u64, u64)>>,
    /// Each Space's materialized Work Outline, shared by every reader (see
    /// [`WorkspaceHost::work_outline_snapshot_marked`]). A Space's slot is
    /// held while it is recomputed, so concurrent readers wait for that one
    /// materialization instead of running their own. Lock order: a slot
    /// before `reg`.
    outline_cache: Mutex<std::collections::HashMap<String, Arc<Mutex<Option<OutlineCacheEntry>>>>>,
    /// The Chat and session fingerprints last computed, each with its kind's
    /// generation: each walks every row of its kind, so it is reused until
    /// one of those rows changes. Lock order: `reg` before this.
    outline_fingerprint: Mutex<OutlineFingerprints>,
    /// Who holds which standing role, with the role rows' generation it was
    /// built at: every agent call looks its chat up here, so the rows are
    /// decoded once per change, not once per lookup. Lock order: `reg`
    /// before this.
    role_holders: Mutex<Option<RoleHolders>>,
}

/// `(standing role rows' generation, holder chat id → role)`.
type RoleHolders = (u64, Arc<std::collections::HashMap<String, mast_proto::StandingRole>>);

/// Change marker of one Space's Work Outline inputs: `(generation of the
/// outline row kinds, fingerprint of the Chat and session fields the outline
/// reads, registry synced)`. Equal markers ⇒ equal inputs.
pub type OutlineMarker = (u64, u64, bool);

/// Memoized halves of the outline's Chat/session fingerprint, each as
/// `(kind generation, fingerprint)`.
#[derive(Default)]
struct OutlineFingerprints {
    chats: Option<(u64, u64)>,
    sessions: Option<(u64, u64)>,
}

struct OutlineCacheEntry {
    /// `work_outline_inputs_generation` when the marker was last confirmed:
    /// unchanged ⇒ no row the outline reads changed, so the marker is not
    /// recomputed.
    inputs_generation: u64,
    marker: OutlineMarker,
    snapshot: Arc<mast_proto::WorkOutlineSnapshot>,
}

/// The refusal for any briefing row write while this build does not
/// advertise `briefing-v1`: until the edge is verified, nothing writes
/// briefing rows, so nothing of them syncs.
pub const BRIEFING_NOT_ENABLED: &str = "The Daily Briefing is not enabled yet.";

/// "This peer is alive" callback (device id) — see `WorkspaceHost::set_peer_alive_hook`.
pub type PeerAliveHook = Arc<dyn Fn(&str) + Send + Sync>;

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

fn check_manager_handoff_reservation(
    doc: &RegistryDoc,
    from: &str,
    to: &str,
    operation: &str,
    scope: Option<&str>,
) -> Result<(), String> {
    let Some(scope) = scope else { return Ok(()) };
    check_standing_handoff_reservation(doc, mast_proto::StandingRoleKind::Manager, from, to, operation, scope)
}

/// `from` still holds the `kind` role on `scope`, the reservation for `to`
/// under `operation` is the saved one, and `from` is not archived.
fn check_standing_handoff_reservation(
    doc: &RegistryDoc,
    kind: mast_proto::StandingRoleKind,
    from: &str,
    to: &str,
    operation: &str,
    scope: &str,
) -> Result<(), String> {
    let owns_role = doc.standing_role_chat(kind, scope).as_deref() == Some(from);
    let owns_reservation = doc
        .pending_standing_hand_off(kind, scope)
        .is_some_and(|pending| {
            pending.from_chat_id == from
                && pending.to_chat_id == to
                && pending.operation_id == operation
        });
    let active = doc
        .chat(from)
        .map_err(|error| error.to_string())?
        .is_some_and(|chat| !chat.archived);
    if !owns_role || !owns_reservation || !active {
        return Err(
            format!(
                "The {} role or its saved reservation changed before handoff could commit",
                if kind == mast_proto::StandingRoleKind::SpaceManager { "Space Manager" } else { "Manager" },
            ),
        );
    }
    Ok(())
}

/// Pure sidebar-preference projection shared by startup watch construction and
/// [`WorkspaceHostInner::publish_sidebar_preferences`].
///
/// Preserves sticky sync readiness (once `synced` is true it never regresses),
/// local handoff ownership (emitted only when `local_handoffs_owned` is true),
/// and offline pin order. Returns `None` when `previous` is already equal so
/// unchanged publishes do not bump `revision` or wake watch subscribers.
fn project_sidebar_preferences(
    doc: &RegistryDoc,
    local_handoffs_owned: bool,
    synced: bool,
    previous: Option<&SidebarPreferencesState>,
) -> Option<SidebarPreferencesState> {
    let preferences = doc.sidebar_preferences();
    let initialized = preferences.is_some();
    let (sections, scheduled_task_order, scheduled_pinned_task_ids, pinned_session_ids) =
        match preferences {
            Some(preferences) => (
                preferences.sections,
                preferences.scheduled_task_order,
                preferences.scheduled_pinned_task_ids,
                preferences.pinned_session_ids,
            ),
            None => (Vec::new(), Vec::new(), Vec::new(), Vec::new()),
        };
    let local_handoffs = if local_handoffs_owned {
        doc.completed_sidebar_handoffs()
    } else {
        Vec::new()
    };
    // Readiness is sticky for this host. A caller that sampled stats
    // before another publisher acquired the lock must not regress it.
    let synced = synced || previous.is_some_and(|current| current.synced);
    let mut projected = SidebarPreferencesState {
        revision: previous.map_or(0, |current| current.revision),
        synced,
        initialized,
        pinned_session_ids,
        sections,
        scheduled_task_order,
        scheduled_pinned_task_ids,
        local_handoffs,
    };
    if let Some(current) = previous {
        if *current == projected {
            return None;
        }
        projected.revision = current.revision + 1;
    }
    Some(projected)
}

#[derive(Clone)]
pub struct WorkspaceHost {
    inner: Arc<WorkspaceHostInner>,
}

enum ChatOrigin {
    Parent(String),
    /// A provisional role chat that also has a parent (tag, parent).
    ProvisionalUnder(String, String),
    Scheduled(mast_proto::ScheduledChat, Option<String>),
    ArchivedExternal(mast_proto::ScheduledChat),
    /// A standing role's first-start chat: born hidden under this provisional
    /// marker (see `mast_proto::standing_role_provisional_tag`).
    Provisional(String),
}

impl WorkspaceHost {
    /// Load (or migrate, or init) the registry, upsert this device's row, start
    /// the change-driven task, and join the edge registry room when configured.
    pub fn open(store: Arc<DocsStore>, config: WorkspaceHostConfig) -> Result<Self, EngineError> {
        Self::open_with_approval_history(store, config, true)
    }

    pub(crate) fn open_with_approval_history(
        store: Arc<DocsStore>,
        config: WorkspaceHostConfig,
        approval_history: bool,
    ) -> Result<Self, EngineError> {
        #[cfg(feature = "startup-bench")]
        let snapshot_started = std::time::Instant::now();
        let snapshot = store.load_snapshot(REGISTRY_DOC_ID)?;
        #[cfg(feature = "startup-bench")]
        eprintln!("BENCH phase | registry_snapshot_read | ms={:.3}", snapshot_started.elapsed().as_secs_f64() * 1000.0);
        #[cfg(feature = "startup-bench")]
        let materialize_started = std::time::Instant::now();
        let mut doc = match snapshot {
            Some(bytes) => RegistryDoc::from_bytes(&bytes, &config.device_id)
                .map_err(|e| EngineError::Other(format!("registry snapshot load failed: {e}")))?,
            None => {
                // MIGRATION (instant, one-time): seed from the legacy Loro
                // workspace snapshot when one exists. Seeds are pending upserts
                // with historical HLCs — the overlay serves the full sidebar
                // immediately, the room converges on first join, and any live
                // write beats a migrated value. The legacy snapshot stays on
                // disk for rollback.
                let mut doc = RegistryDoc::new(&config.device_id);
                match store.load_snapshot(WORKSPACE_DOC_ID) {
                    Ok(Some(bytes)) => {
                        let raw = loro::LoroDoc::new();
                        match raw.import(&bytes) {
                            Ok(_) => {
                                let legacy = WorkspaceDoc::from_doc(raw);
                                match legacy.read_all() {
                                    Ok(state) => match doc.seed_from_workspace(&state) {
                                        Ok(rows) => {
                                            tracing::info!(
                                                rows,
                                                "migrated legacy workspace doc into the registry"
                                            );
                                        }
                                        Err(err) => {
                                            tracing::warn!(error = %err, "workspace migration seed failed");
                                        }
                                    },
                                    Err(err) => {
                                        tracing::warn!(error = %err, "legacy workspace read failed; starting empty");
                                    }
                                }
                            }
                            Err(err) => {
                                tracing::warn!(error = %err, "legacy workspace import failed; starting empty");
                            }
                        }
                    }
                    Ok(None) => {}
                    Err(err) => {
                        tracing::warn!(error = %err, "legacy workspace snapshot load failed; starting empty");
                    }
                }
                doc
            }
        };
        #[cfg(feature = "startup-bench")]
        eprintln!("BENCH phase | registry_decode | ms={:.3}", materialize_started.elapsed().as_secs_f64() * 1000.0);
        // Destructive-break hygiene: the pre-spaces row stays unreachable.
        store.delete_snapshot(LEGACY_WORKSPACE_DOC_ID).ok();

        // Boot: upsert our own device row. A user-set name (RenameDevice is LWW from
        // any device) survives restarts. The old fallback sentinel is repaired with
        // the platform-resolved name because it was never a user-selected name.
        let now = Utc::now();
        let existing = doc
            .read_devices()?
            .into_iter()
            .find(|d| d.id == config.device_id);
        // Keep the per-harness instruction tokens the last probe stamped;
        // the post-boot restamp replaces them with the fresh probe result.
        let capabilities = mast_proto::capabilities::current_preserving_instruction_harnesses(
            existing
                .as_ref()
                .map(|d| d.capabilities.as_slice())
                .unwrap_or_default(),
        );
        doc.upsert_device(&Device {
            id: config.device_id.clone(),
            name: device_name_on_boot(
                existing.as_ref().map(|device| device.name.as_str()),
                &config.device_name,
            ),
            platform: config.platform.clone(),
            last_seen_at: Some(now),
            // First registration stamps `createdAt`; restarts keep the original
            // (the Devices page "Added …" fragment).
            created_at: existing.and_then(|d| d.created_at).or(Some(now)),
            // Every boot restamps the running binary's version (fleet staleness
            // on the Devices page; workspace version — same for every crate).
            version: Some(env!("CARGO_PKG_VERSION").to_string()),
            cursor_sdk_version: Some(mast_harness::CursorHarness::sdk_version().into()),
            capabilities,
        })?;

        // Materialize the previous implicit prompts for existing Spaces. Each
        // row is initialized only when absent, so retries preserve user edits.
        if config.edge.is_none()
            && let Err(error) = migrate_space_pr_prompts(&mut doc, now.timestamp_millis())
        {
            tracing::warn!(%error, "PR prompt migration failed");
        }

        #[cfg(feature = "startup-bench")]
        let settle_started = std::time::Instant::now();
        let local_authority = config.edge.is_none();
        let approval_ledger = if local_authority && approval_history {
            let mut ledger: ApprovalLedger = match store.load_snapshot(LOCAL_APPROVAL_LEDGER_ID)? {
                Some(bytes) => serde_json::from_slice(&bytes).map_err(mast_doc::DocError::from)?,
                None => ApprovalLedger::default(),
            };
            if ledger.recover(now.timestamp_millis()) {
                let bytes = serde_json::to_vec(&ledger).map_err(mast_doc::DocError::from)?;
                store.save_snapshot(LOCAL_APPROVAL_LEDGER_ID, &bytes)?;
            }
            Some(Mutex::new(LocalApprovalHistory { ledger, pending_save: false }))
        } else {
            None
        };
        if local_authority && doc.settle_pending_locally() {
            tracing::info!("settled the local registry's queued writes");
        }
        #[cfg(feature = "startup-bench")]
        eprintln!("BENCH phase | registry_settle | ms={:.3}", settle_started.elapsed().as_secs_f64() * 1000.0);
        #[cfg(feature = "startup-bench")]
        let read_started = std::time::Instant::now();
        let state = doc.read_all()?;
        #[cfg(feature = "startup-bench")]
        eprintln!("BENCH phase | registry_materialize | ms={:.3}", read_started.elapsed().as_secs_f64() * 1000.0);
        let (chats_tx, _) = watch::channel(state.chats);
        let (devices_tx, _) = watch::channel(state.devices);
        let (sessions_tx, _) = watch::channel(state.sessions);
        let (spaces_tx, _) = watch::channel(state.spaces);
        let (sidebar_preferences_tx, _) = watch::channel(
            project_sidebar_preferences(&doc, local_authority, false, None)
                .expect("initial sidebar preference projection always yields a state"),
        );
        let (changed_tx, changed_rx) = watch::channel(0u64);

        let host = Self {
            inner: Arc::new(WorkspaceHostInner {
                peer_leads: std::sync::OnceLock::new(),
                approval_ledger,
                store,
                config,
                reg: Arc::new(Mutex::new(doc)),
                chats_tx,
                before_chat_unarchive: Mutex::new(None),
                before_ensure_chat_work_item: Mutex::new(None),
                chat_archive_transition: Mutex::new(()),
                devices_tx,
                sessions_tx,
                spaces_tx,
                published_generations: Mutex::new(PublishedGenerations::default()),
                publish_lock: Mutex::new(()),
                sidebar_preferences_tx,
                #[cfg(feature = "ui-driver-hooks")]
                writer_cancel: tokio_util::sync::CancellationToken::new(),
                #[cfg(feature = "ui-driver-hooks")]
                writer_task: tokio::sync::Mutex::new(None),
                room: Mutex::new(None),
                changed_tx,
                presence_seen: Mutex::new(std::collections::HashMap::new()),
                peer_alive: Mutex::new(None),
                presence_watch: Mutex::new(PresenceWatch::default()),
                room_joined_at: std::sync::atomic::AtomicI64::new(0),
                pending_ledger_marks: Mutex::new(Vec::new()),
                saved: Mutex::new(None),
                snapshot_stats: SnapshotStats::default(),
                doc_debt: Mutex::new(None),
                approval_proposals: Default::default(),
                local_authority: std::sync::atomic::AtomicBool::new(local_authority),
                briefing_writes: std::sync::atomic::AtomicBool::new(mast_proto::capabilities::briefing_enabled()),
                fail_reparent: std::sync::atomic::AtomicBool::new(false),
                artifact_chat_fingerprint: Mutex::new(None),
                outline_cache: Mutex::new(std::collections::HashMap::new()),
                outline_fingerprint: Mutex::new(OutlineFingerprints::default()),
                role_holders: Mutex::new(None),
            }),
        };
        // Persist immediately: after this boot the migration source is never
        // read again, so the registry snapshot must exist even if the process
        // dies before the first debounced save.
        #[cfg(feature = "startup-bench")]
        let save_started = std::time::Instant::now();
        host.inner.save_snapshot();
        #[cfg(feature = "startup-bench")]
        eprintln!("BENCH phase | registry_save | ms={:.3}", save_started.elapsed().as_secs_f64() * 1000.0);
        host.join_room();
        let weak = Arc::downgrade(&host.inner);
        #[cfg(feature = "ui-driver-hooks")]
        {
            let cancel = host.inner.writer_cancel.clone();
            let task = tokio::spawn(workspace_task(weak, changed_rx, cancel));
            *host.inner.writer_task.try_lock().expect("new writer handle") = Some(task);
        }
        #[cfg(not(feature = "ui-driver-hooks"))]
        tokio::spawn(workspace_task(weak, changed_rx, tokio_util::sync::CancellationToken::new()));
        if host.inner.config.edge.is_some() {
            tokio::spawn(relay_probe_task(Arc::downgrade(&host.inner)));
        }
        Ok(host)
    }

    /// Edge room join — offline-tolerant: a failed join logs and stays local-first.
    fn join_room(&self) {
        let Some(edge) = &self.inner.config.edge else {
            return;
        };
        let org_id = self.inner.config.org_id.clone();
        // Per-dial URL provider: the bearer is re-read on every (re)connect.
        let url = edge.room_url(format!("/registry/{org_id}/ws"));
        self.spawn_join(url, edge.token_changes(), Some(edge.token.clone()));
    }

    /// Test seam: join a registry room at a fixed WebSocket URL without an
    /// `EdgeConfig` — integration tests wire hosts to an in-process mock
    /// server through this. Production always goes through [`Self::join_room`].
    #[doc(hidden)]
    pub fn connect_registry_url(&self, url: &str) {
        // From here on a server acks (and must receive) every write; writes
        // that settled locally go out as re-seeds with their original clocks.
        {
            let mut doc = lock(&self.inner.reg);
            if self
                .inner
                .local_authority
                .swap(false, std::sync::atomic::Ordering::SeqCst)
            {
                doc.queue_rows_for_server();
            }
        }
        self.spawn_join(Arc::new(mast_sync::StaticUrl(url.to_string())), None, None);
    }

    fn spawn_join(
        &self,
        url: Arc<dyn mast_sync::UrlProvider>,
        mut token_changes: Option<tokio::sync::watch::Receiver<u64>>,
        token: Option<Arc<dyn mast_rpc::TokenSource>>,
    ) {
        let org_id = self.inner.config.org_id.clone();
        let reg = self.inner.reg.clone();
        let device_id = self.inner.config.device_id.clone();
        let weak = Arc::downgrade(&self.inner);
        tokio::spawn(async move {
            let mut wake = mast_sync::wake::subscribe();
            let mut online = mast_sync::wake::subscribe_online();
            // `RegistryClient` only self-reconnects AFTER a first successful
            // join; an INITIAL failure (a 500 from an overloaded DO, a token
            // racing a refresh, an edge deploy) must not end this task and
            // leave the device offline until an app restart. Retry the first
            // join on a capped, jittered backoff so a transient blip self-heals.
            let mut backoff = JOIN_RETRY_BASE;
            loop {
                if weak.upgrade().is_none() {
                    return; // host dropped
                }
                let tuning = RegistryTuning {
                    probe_quiet: REGISTRY_PROBE_QUIET,
                };
                // Production path (token present): dual transport — the WS
                // dials as before, and a plain-HTTPS pull/push seam derived
                // from the same URL provider bootstraps the doc in ~1 RTT
                // and keeps syncing at backoff cadence when the socket can't
                // connect (airplane-wifi networks strip WS upgrades).
                let result = if token.is_some() {
                    RegistryClient::connect_via_transport(
                        url.clone(),
                        reg.clone(),
                        &device_id,
                        tuning,
                        Arc::new(WsDerivedRegistryTransport::new(url.clone())),
                    )
                    .await
                } else {
                    RegistryClient::connect_via_tuned(url.clone(), reg.clone(), &device_id, tuning)
                        .await
                };
                match result {
                    Ok(client) => {
                        let client = Arc::new(client);
                        client.set_presence(now_ms());
                        let mut events = client.events();
                        if token_revoked(&token).await {
                            return;
                        }
                        let Some(inner) = weak.upgrade() else { return };
                        *lock(&inner.room) = Some(client.clone());
                        inner
                            .room_joined_at
                            .store(now_ms(), std::sync::atomic::Ordering::Relaxed);
                        inner.bump_changed();
                        tracing::info!(org = %org_id, "registry room joined");
                        drop(inner);
                        // The slot is the sole owner. This lets engine-level
                        // revocation close the socket synchronously by taking it.
                        drop(client);
                        // The event pump lives for the client's whole life
                        // (across its self-reconnects); it ends only when the
                        // client is dropped at host teardown.
                        loop {
                            tokio::select! {
                                event = events.recv() => match event {
                                    Ok(mast_sync::RegistryEvent::Connected) => {
                                        let Some(inner) = weak.upgrade() else { return };
                                        // Re-join: restart the dial gate's
                                        // warm-up clock (presence map is empty
                                        // again; silence isn't evidence yet).
                                        inner
                                            .room_joined_at
                                            .store(now_ms(), std::sync::atomic::Ordering::Relaxed);
                                        inner.bump_changed();
                                    }
                                    Ok(mast_sync::RegistryEvent::Applied) => {
                                        let Some(inner) = weak.upgrade() else { return };
                                        inner.bump_changed();
                                    }
                                    Ok(mast_sync::RegistryEvent::Presence) => {
                                        let Some(inner) = weak.upgrade() else { return };
                                        inner.publish();
                                    }
                                    Ok(mast_sync::RegistryEvent::Disconnected) => {}
                                    Err(tokio::sync::broadcast::error::RecvError::Lagged(_)) => {}
                                    Err(tokio::sync::broadcast::error::RecvError::Closed) => break,
                                },
                                _ = token_changed(&mut token_changes) => {
                                    if token_revoked(&token).await {
                                        tracing::info!(org = %org_id,
                                            "registry credentials removed; leaving room");
                                        break;
                                    }
                                }
                            }
                        }
                        if let Some(inner) = weak.upgrade() {
                            *lock(&inner.room) = None;
                        }
                        return;
                    }
                    Err(err) => {
                        tracing::warn!(org = %org_id, error = %err, backoff_ms = backoff.as_millis() as u64,
                            "registry room join failed; retrying");
                    }
                }
                // Drain stale online events so only successes DURING this
                // wait cut it short (our own failed dial doesn't count).
                while online.try_recv().is_ok() {}
                tokio::select! {
                    _ = tokio::time::sleep(backoff + join_retry_jitter()) => {
                        backoff = (backoff * 2).min(JOIN_RETRY_CAP);
                    }
                    _ = wake.recv() => {
                        backoff = JOIN_RETRY_BASE;
                    }
                    _ = online.recv() => {
                        backoff = JOIN_RETRY_BASE;
                    }
                    _ = token_changed(&mut token_changes) => {
                        if token_revoked(&token).await {
                            return;
                        }
                        backoff = JOIN_RETRY_BASE;
                    }
                }
            }
        });
    }

    /// Close the current registry membership before account-scoped state is
    /// drained. The auth signal prevents an in-flight join from replacing it.
    pub fn disconnect_edge(&self) {
        lock(&self.inner.room).take();
    }

    /// Wire the "peer is alive" signal (fresh presence heartbeat) to a callback —
    /// the engine points this at `LinkCache::reset_cooldown`.
    pub fn set_peer_alive_hook(&self, hook: PeerAliveHook) {
        *lock(&self.inner.peer_alive) = Some(hook);
    }

    /// Test seam: write a foreign device row (the relay version gate and the
    /// dial gate read these; production rows arrive via registry sync).
    #[doc(hidden)]
    pub fn upsert_device_row(&self, device: &Device) {
        if let Err(err) = self.mutate(|doc| doc.upsert_device(device)) {
            tracing::warn!(error = %err, "device row upsert failed");
        }
    }

    /// Test seam: apply registry rows as if a peer (or a newer build) had
    /// written them (malformed-row tests; production rows arrive via sync).
    #[doc(hidden)]
    pub fn apply_registry_rows(&self, seq: u64, rows: Vec<mast_doc::RegistryRow>) -> bool {
        self.mutate(|doc| doc.apply_rows(seq, rows))
    }

    /// Dial-gate verdict for `LinkCache` (park dials to registry-dark peers).
    /// `Dark` requires positive evidence; every ambiguous state — registry
    /// room down or still in its warm-up window, unknown device, heartbeat in
    /// the gray zone — stays `Unknown`, because a dead registry room (rows
    /// down, relay fine: the 2026-08-18 03:45 incident shape) must never
    /// park the relay. Un-park is presence-driven: heartbeats resume → the
    /// verdict flips and the peer-alive hook clears any dial cooldown.
    pub fn peer_liveness(&self, device_id: &str) -> mast_rpc::PeerLiveness {
        use mast_rpc::PeerLiveness::{Dark, Live, Unknown};
        if device_id == self.inner.config.device_id {
            return Live;
        }
        let now = now_ms();
        let (connected, live_beat) = {
            let room = lock(&self.inner.room);
            match room.as_ref() {
                Some(room) => (
                    room.stats().connected,
                    room.presence().get(device_id).copied(),
                ),
                None => (false, None),
            }
        };
        if !connected {
            return Unknown;
        }
        let cached = lock(&self.inner.presence_seen).get(device_id).copied();
        match live_beat.into_iter().chain(cached).max() {
            Some(ms) if now.saturating_sub(ms) < PRESENCE_FRESH_MS => Live,
            Some(ms) if now.saturating_sub(ms) >= DIAL_GATE_DARK_MS => Dark,
            Some(_) => Unknown,
            None => {
                // Never heard this device beat. Silence is only evidence once
                // OUR room has been joined long enough to have heard it.
                let joined_at = self
                    .inner
                    .room_joined_at
                    .load(std::sync::atomic::Ordering::Relaxed);
                if joined_at == 0 || now.saturating_sub(joined_at) < DIAL_GATE_WARMUP_MS {
                    return Unknown;
                }
                // Fall back to the durable row: a device whose last stamped
                // sighting is ancient AND which isn't beating now is dark.
                let row_seen = self
                    .read(|doc| doc.read_devices())
                    .ok()
                    .into_iter()
                    .flatten()
                    .find(|d| d.id == device_id)
                    .and_then(|d| d.last_seen_at)
                    .map(|at| at.timestamp_millis());
                match row_seen {
                    Some(ms) if now.saturating_sub(ms) >= DIAL_GATE_DARK_MS => Dark,
                    _ => Unknown,
                }
            }
        }
    }

    pub fn device_id(&self) -> &str {
        &self.inner.config.device_id
    }

    /// Whether this engine alone writes the registry: it started with no
    /// server configured and none has been joined since. A device that was
    /// synced earlier and signed out reads true again, so callers pair this
    /// with their own same-device checks.
    pub fn is_local_authority(&self) -> bool {
        self.inner.local_authority.load(std::sync::atomic::Ordering::SeqCst)
    }

    /// This engine's device-local store directory (sidecar files that never
    /// sync, e.g. `StartPrReview` replies).
    pub(crate) fn store_root(&self) -> std::path::PathBuf {
        self.inner.store.root().to_path_buf()
    }

    pub fn connected(&self) -> bool {
        lock(&self.inner.room)
            .as_ref()
            .is_some_and(|room| room.stats().connected)
    }

    pub(crate) fn open_approval_proposals(&self, path: std::path::PathBuf) {
        self.inner.approval_proposals.open(path);
    }

    pub(crate) fn approval_proposals(&self) -> &crate::approval_proposals::ProposalLedger {
        &self.inner.approval_proposals
    }

    /// True once this replica has applied a server state this process (WS
    /// hello answer or HTTPS pull) — or when no edge is configured at all
    /// (local-only: the local table IS the whole truth). Destructive repair
    /// (the orphan sweep) gates on this: a replica that has not heard from
    /// the server this boot may be arbitrarily behind (gapped cursor,
    /// pre-heal, offline at boot), and "row absent locally" on such a view
    /// is not evidence of deletion.
    pub fn registry_synced(&self) -> bool {
        if self.inner.config.edge.is_none() {
            return true;
        }
        lock(&self.inner.room)
            .as_ref()
            .is_some_and(|room| room.stats().synced)
    }

    /// Probe the registry room's liveness NOW (window-focus sweep). Probes are
    /// deadline-checked in the client: an unanswered probe tears the session
    /// down for a fresh socket, so a deaf-receiving room (2026-08-04 incident)
    /// heals within seconds of the user looking at the app.
    pub fn probe(&self) {
        if let Some(room) = lock(&self.inner.room).as_ref() {
            room.probe();
        }
    }

    /// Registry room introspection for SyncStatus / `zeron sync`.
    /// `None` = no room yet (edge-less, or the initial join is still retrying).
    pub fn sync_status(&self) -> Option<mast_sync::RoomStatsSnapshot> {
        lock(&self.inner.room).as_ref().map(|room| room.stats())
    }

    /// The registry room's reconnect posture (next-dial deadline + sticky
    /// last failure) for the connectivity stream. `None` = no room yet.
    pub fn reconnect_state(&self) -> Option<mast_sync::ReconnectState> {
        lock(&self.inner.room)
            .as_ref()
            .map(|room| room.reconnect_state())
    }

    /// Whether this engine was configured with edge transports at all
    /// (`false` = local profile: connectivity is `Disabled`, hide the pill).
    pub fn edge_expected(&self) -> bool {
        self.inner.config.edge.is_some()
    }

    // ── registry access helpers ─────────────────────────────────────────────

    /// Run a mutation under the registry lock, then, when it wrote anything,
    /// wake the publish/persist task and push the write to the room. A
    /// closure that wrote nothing (a check that found nothing to do) wakes
    /// no watcher: every bump republishes the lists and re-runs each change
    /// watcher.
    #[track_caller]
    fn mutate<R>(&self, f: impl FnOnce(&mut RegistryDoc) -> R) -> R {
        let site = std::panic::Location::caller();
        let (result, wrote) = {
            let mut timer = crate::perf_probe::LockTimer::at(site);
            let mut doc = lock(&self.inner.reg);
            timer.locked();
            let before = doc.generation();
            let result = f(&mut doc);
            self.inner.settle_if_local(&mut doc);
            let wrote = doc.generation() != before;
            if crate::perf_probe::enabled() {
                let at = format!("{}:{}", site.file(), site.line());
                let kinds = doc.kinds_changed_since(before);
                if kinds.is_empty() {
                    crate::perf_probe::count_dyn("registry.mutate_noop @ ", &at);
                }
                for kind in kinds {
                    crate::perf_probe::count_dyn("registry.write ", &format!("{kind} @ {at}"));
                }
            }
            drop(doc);
            (result, wrote)
        };
        if wrote {
            self.inner.bump_changed();
            if let Some(room) = lock(&self.inner.room).as_ref() {
                room.nudge();
            }
        }
        result
    }

    #[track_caller]
    fn read<R>(&self, f: impl FnOnce(&RegistryDoc) -> R) -> R {
        let mut timer = crate::perf_probe::LockTimer::start();
        let doc = lock(&self.inner.reg);
        timer.locked();
        let result = f(&doc);
        drop(doc);
        drop(timer);
        result
    }

    /// Test seam: run `f` as one registry mutation, so a test can seed
    /// thousands of rows with one change notification instead of one each.
    #[cfg(any(test, feature = "test-hooks"))]
    #[doc(hidden)]
    pub fn mutate_registry_for_test<R>(&self, f: impl FnOnce(&mut RegistryDoc) -> R) -> R {
        self.mutate(f)
    }

    /// A Space's directive ledger resolved at `now_ms`.
    pub fn directive_views(
        &self,
        space_id: &str,
        now_ms: i64,
    ) -> Vec<mast_proto::directives::DirectiveView> {
        self.read(|doc| doc.directive_views(space_id, now_ms))
    }

    /// A Space's directive set revisions, oldest generation first.
    pub fn directive_set_revisions(
        &self,
        space_id: &str,
    ) -> Vec<mast_proto::directives::DirectiveSetRevision> {
        self.read(|doc| doc.directive_set_revisions(space_id))
    }

    /// `work_item_id` and its effective ancestors, nearest first, and the
    /// nearest project among them.
    pub fn item_ancestry(&self, space_id: &str, work_item_id: &str) -> (Vec<String>, Option<String>) {
        self.read(|doc| {
            (
                doc.item_ancestry(space_id, work_item_id),
                doc.project_of_item(space_id, work_item_id),
            )
        })
    }

    /// The chat row as currently known (overlay view).
    #[track_caller]
    pub fn chat(&self, chat_id: &str) -> Result<Option<Chat>, EngineError> {
        Ok(self.read(|doc| doc.chat(chat_id))?)
    }

    /// The space row as currently known (overlay view).
    pub fn space(&self, space_id: &str) -> Result<Option<Space>, EngineError> {
        Ok(self.read(|doc| doc.space(space_id))?)
    }

    #[track_caller]
    pub fn read_chats(&self) -> Result<Vec<Chat>, EngineError> {
        Ok(self.read(|doc| doc.read_chats())?)
    }

    pub fn standing_role_completion_notified(&self, role: mast_proto::StandingRoleKind, scope_item_id: &str) -> bool {
        self.read(|doc| doc.standing_role_completion_notified(role, scope_item_id))
    }

    pub fn set_standing_role_completion_notified(&self, role: mast_proto::StandingRoleKind, scope_item_id: &str, notified: bool) -> Result<(), String> {
        self.mutate(|doc| doc.set_standing_role_completion_notified(role, scope_item_id, notified))
    }

    /// Re-parent `from`'s children under `to` without hand-off provenance.
    pub fn reparent_chat_children(&self, from: &str, to: &str) -> Result<Vec<String>, String> {
        if self.inner.fail_reparent.load(std::sync::atomic::Ordering::SeqCst) {
            return Err("injected re-parent failure".into());
        }
        self.mutate(|doc| Ok(doc.reparent_chat_children(from, to)))
    }

    /// Make `reparent_chat_children` fail until cleared. For tests of that
    /// error path.
    #[doc(hidden)]
    pub fn set_fail_reparent_chat_children(&self, fail: bool) {
        self.inner.fail_reparent.store(fail, std::sync::atomic::Ordering::SeqCst);
    }

    /// Point `chat_id` at `new_parent` (`None` detaches it); see
    /// `RegistryDoc::set_chat_parent`. `Ok(false)` when nothing changed.
    pub fn set_chat_parent(&self, chat_id: &str, new_parent: Option<&str>, actor: &str, at_ms: i64) -> Result<bool, String> {
        self.mutate(|doc| doc.set_chat_parent(chat_id, new_parent, actor, at_ms))
    }

    pub fn hand_off_chat_children(&self, from: &str, to: &str, actor: &str, at_ms: i64) -> Result<(Vec<String>, bool), String> {
        self.mutate(|doc| doc.hand_off_chat_children(from, to, actor, at_ms))
    }

    /// The live chat `chat_id`'s parent resolves to once recorded hand-offs
    /// are followed through archived chats (`None` without a parent).
    pub fn live_parent(&self, chat_id: &str) -> Option<String> {
        self.read(|doc| doc.live_parent(chat_id))
    }

    /// The chat a recorded hand-off made out of `chat_id`, if any.
    pub fn handed_off_to(&self, chat_id: &str) -> Option<String> {
        self.read(|doc| doc.hand_off_successor(chat_id))
    }

    /// Whether a chat's own build jobs should be cancelled: it is archived (or gone) and no
    /// hand-off successor took over its work.
    pub fn archived_without_successor(&self, chat_id: &str) -> bool {
        match self.chat(chat_id) {
            Ok(Some(chat)) => chat.archived && self.superseded_by(chat_id).is_none(),
            Ok(None) => true,
            Err(_) => false,
        }
    }

    /// The chat a terminal hand-off made out of `chat_id`: set only when the
    /// hand-off ended the chat (archived it or rotated its role), read from the
    /// chat's own marker. Unlike [`Self::handed_off_to`] it never matches a
    /// hand-off that archived nothing, and it does not need the successor's row.
    pub fn superseded_by(&self, chat_id: &str) -> Option<String> {
        self.read(|doc| doc.superseded_by(chat_id))
    }

    /// Whether this device is the chat's host: its row exists and names this
    /// device. Unlike [`Self::is_host`], an unknown chat or an unreadable row is
    /// not ours, so nothing is confirmed on a guess.
    pub fn hosted_here(&self, chat_id: &str) -> bool {
        matches!(self.read(|doc| doc.chat(chat_id)), Ok(Some(chat)) if chat.device_id == self.inner.config.device_id)
    }

    /// The predecessor `chat_id` waits on, when it is the successor of a
    /// hand-off whose predecessor is not yet confirmed stopped (its turns wait;
    /// durable across restarts).
    pub fn hand_off_awaiting_stop(&self, chat_id: &str) -> Option<String> {
        self.read(|doc| doc.hand_off_awaiting_stop(chat_id))
    }

    /// The newest successors of terminal hand-offs whose predecessor is
    /// confirmed stopped, newest first.
    pub fn recent_terminal_hand_off_successors(&self, limit: usize) -> Vec<String> {
        self.read(|doc| doc.recent_terminal_hand_off_successors(limit))
    }

    /// Chats a terminal hand-off ended whose stop is not confirmed yet.
    pub fn hand_off_stops_pending(&self) -> Vec<String> {
        self.read(|doc| doc.hand_off_stops_pending())
    }

    /// Record, durably, that a handed-off chat is confirmed stopped.
    pub fn mark_hand_off_stopped(&self, chat_id: &str) -> Result<bool, String> {
        self.mutate(|doc| doc.mark_hand_off_stopped(chat_id))
    }

    /// Archive a chat with no standing role and mark it handed off to `to`.
    pub(crate) fn end_chat_by_hand_off(&self, from: &str, to: &str) -> Result<(), String> {
        self.mutate(|doc| doc.end_chat_by_hand_off(from, to))
    }

    /// Point chats left under an archived hand-off predecessor at its live
    /// successor. Idempotent. Returns the chats moved.
    pub fn repair_stale_parent_chats(&self) -> Vec<String> {
        self.mutate(|doc| doc.repair_stale_parents())
    }

    pub fn standing_role(&self, role: mast_proto::StandingRoleKind, scope_item_id: &str) -> Option<mast_proto::StandingRole> {
        self.read(|doc| doc.standing_role(role, scope_item_id))
    }

    pub fn manager_role_upgrade(
        &self,
        chat_id: &str,
    ) -> mast_doc::work_outline::instructions::ManagerRoleUpgrade {
        self.read(|doc| doc.manager_role_upgrade(chat_id))
    }

    /// Whether `chat_id`'s selected instruction revision is behind the
    /// directive ledger as of `now_ms`.
    pub fn directive_refresh(
        &self,
        chat_id: &str,
        now_ms: i64,
    ) -> mast_doc::work_outline::instructions::DirectiveRefresh {
        self.read(|doc| doc.directive_refresh(chat_id, now_ms))
    }

    /// Record the directive set revision a hand-off gave its successor.
    pub fn record_hand_off_directive_revision(
        &self,
        chat_id: &str,
        revision_id: &str,
    ) -> Result<bool, mast_doc::DocError> {
        self.mutate(|doc| doc.record_hand_off_directive_revision(chat_id, revision_id))
    }

    /// The directive set revision recorded for `chat_id`'s hand-off, if any.
    pub fn hand_off_directive_revision(&self, chat_id: &str) -> Option<String> {
        self.read(|doc| doc.hand_off_directive_revision(chat_id))
    }

    pub fn chat_is_manager(&self, chat_id: &str) -> bool {
        self.read(|doc| doc.chat_is_manager(chat_id))
    }

    /// Whether `chat_id` is a Lead (local, a reserved successor, a first start
    /// or one a paired Manager started here), whose runs are always read-only.
    pub fn chat_is_lead(&self, chat_id: &str) -> bool {
        self.read(|doc| doc.chat_is_lead(chat_id)) || self.peer_lead_item(chat_id).is_some()
    }

    /// Whether `chat_id` is, or is about to become, a Space Manager.
    pub fn chat_is_space_manager(&self, chat_id: &str) -> bool {
        self.read(|doc| doc.chat_is_space_manager(chat_id))
    }

    /// Whether `chat_id` ever held a Space Manager role (on or off).
    pub fn chat_was_space_manager(&self, chat_id: &str) -> bool {
        self.read(|doc| doc.chat_was_space_manager(chat_id))
    }

    /// Every chat's held role and Space Manager standing, in one registry
    /// read (see [`mast_doc::RegistryDoc::chat_role_flags`]).
    pub fn chat_role_flags(&self) -> mast_doc::ChatRoleFlags {
        self.read(|doc| doc.chat_role_flags())
    }

    /// [`Self::chat_role_flags`] for these chats only, from per-chat reads:
    /// cheaper than the full pass when a caller looks at a handful.
    pub fn chat_role_flags_of<'a>(&self, chat_ids: impl IntoIterator<Item = &'a str>) -> mast_doc::ChatRoleFlags {
        self.read(|doc| {
            let holders = self.role_holders(doc);
            let mut flags = mast_doc::ChatRoleFlags::default();
            for id in chat_ids {
                if let Some(role) = holders.get(id) {
                    flags.held.insert(id.to_owned(), role.role);
                }
                if doc.chat_is_space_manager(id) || doc.chat_was_space_manager(id) {
                    flags.space_managers.insert(id.to_owned());
                }
            }
            flags
        })
    }

    /// The Space `chat_id` administers as its Space Manager right now.
    pub fn space_manager_space_of_chat(&self, chat_id: &str) -> Option<String> {
        self.read(|doc| {
            let role = self.role_holders(doc).get(chat_id).cloned()?;
            doc.space_manager_space_of_role(chat_id, &role)
        })
    }

    /// [`Self::space_manager_space_of_chat`] for a chat whose role the
    /// caller already read.
    pub fn space_manager_space_of_role(&self, chat_id: &str, role: &mast_proto::StandingRole) -> Option<String> {
        self.read(|doc| doc.space_manager_space_of_role(chat_id, role))
    }

    /// The Space Manager's instruction entries (built-in role text, then the
    /// Space root's own), for the envelope its first prompt carries.
    pub fn space_manager_instruction_entries(&self, space_id: &str) -> Vec<mast_proto::InstructionRevisionEntry> {
        self.read(|doc| doc.space_manager_instruction_entries(space_id))
    }

    /// The Space's Space Manager row, on or off.
    pub fn space_manager(&self, space_id: &str) -> Option<mast_proto::StandingRole> {
        self.read(|doc| doc.space_manager(space_id))
    }

    /// Whether the user lets this Space's Space Manager skip the bulk-change
    /// confirmation.
    pub fn space_manager_skips_bulk_confirmation(&self, space_id: &str) -> bool {
        self.read(|doc| doc.space_manager_skips_bulk_confirmation(space_id))
    }

    /// Turn the Space's Space Manager on or off (see
    /// `RegistryDoc::set_space_manager_enabled`), saved before it returns.
    pub fn set_space_manager_enabled(
        &self,
        space_id: &str,
        enabled: bool,
        operation_id: &str,
    ) -> Result<mast_doc::registry::SpaceManagerToggle, String> {
        let toggle = self.mutate(|doc| doc.set_space_manager_enabled(space_id, enabled, operation_id))?;
        self.persist_registry_now().map_err(|e| e.to_string())?;
        Ok(toggle)
    }

    /// Record the user's bulk-confirmation choice for the Space Manager.
    pub fn set_space_manager_skip_bulk_confirmation(
        &self,
        space_id: &str,
        skip: bool,
        operation_id: &str,
    ) -> Result<(), String> {
        self.mutate(|doc| doc.set_space_manager_skip_bulk_confirmation(space_id, skip, operation_id))?;
        self.persist_registry_now().map_err(|e| e.to_string())
    }

    /// Turn-offs of Space Managers in Spaces this device owns, not acted on yet.
    pub fn space_manager_disables_pending(&self) -> Vec<mast_doc::registry::SpaceManagerDisablePending> {
        let device = self.device_id().to_owned();
        self.read(|doc| doc.space_manager_disables_pending(&device))
    }

    /// Record that this owner acted on the Space Manager turn-off.
    pub fn mark_space_manager_disable_handled(&self, space_id: &str, disabled_at_ms: i64) -> Result<(), String> {
        self.mutate(|doc| doc.mark_space_manager_disable_handled(space_id, disabled_at_ms))
    }

    /// Whether `chat_id` is a Manager whose runs are read-only right now (a
    /// Space Manager always is).
    pub fn manager_runs_read_only(&self, chat_id: &str) -> bool {
        self.read(|doc| doc.manager_runs_read_only(chat_id))
    }

    /// The project `chat_id` is the Manager of, will be (a reserved hand-off
    /// successor) or is first starting as, read now.
    pub fn manager_scope_item_of_chat(&self, chat_id: &str) -> Option<String> {
        self.read(|doc| doc.manager_scope_item_of_chat(chat_id))
    }

    pub fn standing_role_chat(&self, role: mast_proto::StandingRoleKind, scope_item_id: &str) -> Option<String> {
        self.read(|doc| doc.standing_role_chat(role, scope_item_id))
    }

    pub fn standing_roles(&self) -> Vec<mast_proto::StandingRole> {
        self.read(|doc| doc.standing_roles())
    }

    /// Tell the host where to ask whether a chat is a peer-started Lead.
    pub fn set_peer_leads(&self, lookup: Arc<dyn crate::peer_link::RemoteReportSink>) {
        let _ = self.inner.peer_leads.set(lookup);
    }

    /// The `leadItemId` a paired Manager started `chat_id` with, if it is a
    /// Lead started that way.
    pub fn peer_lead_item(&self, chat_id: &str) -> Option<String> {
        self.inner.peer_leads.get()?.lead_item_of(chat_id)
    }

    /// The role `chat_id` holds right now; a superseded chat holds none.
    pub fn standing_role_of_chat(&self, chat_id: &str) -> Option<mast_proto::StandingRole> {
        self.read(|doc| self.role_holders(doc).get(chat_id).cloned())
    }

    /// The holder index at `doc`'s current role rows, rebuilt only when a
    /// role row changed since it was last built.
    fn role_holders(&self, doc: &RegistryDoc) -> Arc<std::collections::HashMap<String, mast_proto::StandingRole>> {
        let generation = doc.kinds_generation(&[mast_doc::KIND_STANDING_ROLES]);
        let mut memo = lock(&self.inner.role_holders);
        match memo.as_ref() {
            Some((at, holders)) if *at == generation => holders.clone(),
            _ => {
                let holders = Arc::new(doc.standing_roles_by_holder());
                *memo = Some((generation, holders.clone()));
                holders
            }
        }
    }

    pub fn adopt_standing_role(
        &self,
        role: mast_proto::StandingRoleKind,
        scope_item_id: &str,
        chat_id: &str,
        fallback_chain: &[mast_proto::StandingRoleModel],
    ) -> Result<mast_proto::StandingRole, String> {
        // Only the chat's own host adopts it: that is the device whose
        // hand-offs rotate the role (and it runs this build, which supports
        // `standing-role-handoff-v1`).
        let host = self.read(|doc| doc.chat(chat_id)).map_err(|e| e.to_string())?
            .ok_or("chat does not exist")?.device_id;
        if host != self.device_id() {
            return Err("a role can only be adopted on the chat's own host".into());
        }
        self.mutate(|doc| doc.adopt_standing_role(role, scope_item_id, chat_id, fallback_chain))
    }

    pub(crate) fn adopt_project_manager(
        &self,
        item_id: &str,
        chat_id: &str,
    ) -> Result<mast_proto::StandingRole, String> {
        self.mutate(|doc| {
            if !doc.chat(chat_id).ok().flatten().is_some_and(|chat| chat.device_id == self.device_id()) {
                return Err("a role can only be adopted on the chat's own host".into());
            }
            doc.check_project_manager_start(item_id).map_err(|error| error.to_wire_message())?;
            doc.adopt_standing_role(mast_proto::StandingRoleKind::Manager, item_id, chat_id, &[])
        })
    }

    /// Put an existing chat into an item role and move it under its parent
    /// role's chat, in one registry batch (see `RegistryDoc::adopt_item_role`).
    pub(crate) fn adopt_item_role(
        &self,
        role: mast_proto::StandingRoleKind,
        item_id: &str,
        chat_id: &str,
        parent_chat_id: Option<&str>,
    ) -> Result<mast_proto::StandingRole, String> {
        self.mutate(|doc| {
            if !doc.chat(chat_id).ok().flatten().is_some_and(|chat| chat.device_id == self.device_id()) {
                return Err("a role can only be adopted on the chat's own host".into());
            }
            doc.adopt_item_role(role, item_id, chat_id, parent_chat_id)
        })
    }

    /// Adopt the role's provisional first-start chat and clear its marker in
    /// one registry batch (see `RegistryDoc::activate_standing_role_chat`).
    pub fn activate_standing_role_chat(
        &self,
        role: mast_proto::StandingRoleKind,
        scope_item_id: &str,
        chat_id: &str,
        fallback_chain: &[mast_proto::StandingRoleModel],
    ) -> Result<mast_proto::StandingRole, String> {
        let host = self.read(|doc| doc.chat(chat_id)).map_err(|e| e.to_string())?
            .ok_or("chat does not exist")?.device_id;
        if host != self.device_id() {
            return Err("a role can only be adopted on the chat's own host".into());
        }
        self.mutate(|doc| doc.activate_standing_role_chat(role, scope_item_id, chat_id, fallback_chain))
    }

    /// Unadopted first-start chats of this role, oldest first.
    pub fn provisional_role_chats(
        &self,
        role: mast_proto::StandingRoleKind,
        scope_item_id: &str,
    ) -> Vec<Chat> {
        let mut chats: Vec<Chat> = self
            .read_chats()
            .unwrap_or_default()
            .into_iter()
            .filter(|chat| !chat.archived && chat.is_provisional_for(role, scope_item_id))
            .collect();
        chats.sort_by(|a, b| a.created_at.cmp(&b.created_at).then_with(|| a.id.cmp(&b.id)));
        chats
    }

    /// Create the hidden first-start chat of a standing role. It carries the
    /// provisional marker from the moment it exists, so no surface that hides
    /// superseded role chats ever lists it.
    pub fn create_provisional_role_chat(
        &self,
        chat_id: &str,
        space_id: &str,
        config: Option<ChatConfig>,
        cwd: String,
        tag: String,
    ) -> Result<(), EngineError> {
        self.create_provisional_role_chat_under(chat_id, space_id, config, cwd, tag, None)
    }

    /// As [`Self::create_provisional_role_chat`], with a parent chat (a Lead's
    /// parent is its Manager).
    pub fn create_provisional_role_chat_under(
        &self,
        chat_id: &str,
        space_id: &str,
        config: Option<ChatConfig>,
        cwd: String,
        tag: String,
        parent: Option<String>,
    ) -> Result<(), EngineError> {
        self.create_chat_with_origin(
            chat_id,
            Some(space_id),
            None,
            config,
            Some(cwd),
            Some(match parent {
                Some(parent) => ChatOrigin::ProvisionalUnder(tag, parent),
                None => ChatOrigin::Provisional(tag),
            }),
        )
    }

    /// Whether `chat_id` holds, or was superseded in, a standing role. Hand-offs
    /// of such chats need a host that moves roles.
    pub fn chat_in_standing_role(&self, chat_id: &str) -> bool {
        self.read(|doc| {
            doc.standing_role_of_chat(chat_id).is_some()
                || doc.chat(chat_id).ok().flatten().is_some_and(|c| c.is_standing_role_predecessor())
        })
    }

    /// Persist the source's chosen successor before a hand-off launch writes
    /// anything. See `RegistryDoc::reserve_standing_role_hand_off`.
    pub fn reserve_standing_role_hand_off(&self, from: &str, to: &str, operation_id: &str, to_space: Option<&str>) -> Result<(), String> {
        self.mutate(|doc| doc.reserve_standing_role_hand_off(from, to, operation_id, to_space))
    }

    /// Abandon the uncommitted hand-off `from -> to`. See
    /// `RegistryDoc::abandon_standing_role_hand_off`.
    pub fn abandon_standing_role_hand_off(&self, from: &str, to: &str, operation_id: &str) -> Result<Vec<String>, String> {
        self.mutate(|doc| doc.abandon_standing_role_hand_off(from, to, operation_id))
    }

    /// The part-done hand-off from the role chat `from`, if workers already moved.
    pub fn part_done_hand_off_from(&self, from: &str) -> Option<mast_proto::PendingStandingHandOff> {
        self.read(|doc| doc.part_done_hand_off_from(from))
    }

    /// Whether `chat_id` holds the Manager role of `scope_item_id`, is about to
    /// (a provisional first start or a reserved hand-off successor), or neither,
    /// read from one registry snapshot so adoption cannot land between the
    /// holder and the reservation being looked at.
    pub fn manager_claim(&self, chat_id: &str, scope_item_id: &str) -> ManagerClaim {
        self.read(|doc| {
            let kind = mast_proto::StandingRoleKind::Manager;
            let holds = doc
                .standing_role(kind, scope_item_id)
                .is_some_and(|role| role.current_chat_id.as_deref() == Some(chat_id));
            if holds {
                return ManagerClaim::Holds;
            }
            let Some(chat) = doc.chat(chat_id).ok().flatten().filter(|chat| !chat.archived) else {
                return ManagerClaim::None;
            };
            let reserved = doc
                .pending_standing_hand_off(kind, scope_item_id)
                .is_some_and(|pending| pending.to_chat_id == chat_id);
            if chat.is_provisional_for(kind, scope_item_id) || reserved {
                ManagerClaim::Pending
            } else {
                ManagerClaim::None
            }
        })
    }

    /// The project a chat manages or is about to manage, as `(space id, project
    /// item id, how the chat stands to the role)`, read from one registry
    /// snapshot: the holder, a first start's provisional marker and a reserved
    /// hand-off are all looked at together, so adoption cannot land between
    /// them and lose the project.
    #[track_caller]
    pub fn manager_scope(&self, chat_id: &str) -> Option<(String, String, ManagerClaim)> {
        self.read(|doc| {
            let kind = mast_proto::StandingRoleKind::Manager;
            if let Some(role) = doc.standing_role_of_chat(chat_id).filter(|role| role.role == kind) {
                let space = doc.work_item_space(&role.scope_item_id)?;
                return Some((space, role.scope_item_id, ManagerClaim::Holds));
            }
            let chat = doc.chat(chat_id).ok().flatten().filter(|chat| !chat.archived)?;
            let item = chat
                .standing_role_provisional_scope(kind)
                .map(str::to_owned)
                .or_else(|| {
                    doc.standing_roles()
                        .into_iter()
                        .filter(|role| role.role == kind)
                        .find(|role| {
                            doc.pending_standing_hand_off(role.role, &role.scope_item_id)
                                .is_some_and(|pending| pending.to_chat_id == chat_id)
                        })
                        .map(|role| role.scope_item_id)
                })?;
            let space = doc.work_item_space(&item)?;
            Some((space, item, ManagerClaim::Pending))
        })
    }

    pub fn pending_standing_hand_off(&self, role: mast_proto::StandingRoleKind, scope_item_id: &str) -> Option<mast_proto::PendingStandingHandOff> {
        self.read(|doc| doc.pending_standing_hand_off(role, scope_item_id))
    }

    pub(crate) fn pending_manager_handoff_to(
        &self,
        chat: &str,
    ) -> Option<mast_proto::PendingStandingHandOff> {
        self.read(|doc| {
            doc.standing_roles()
                .into_iter()
                .filter(|role| {
                    role.role == mast_proto::StandingRoleKind::Manager
                        && role.state == mast_proto::StandingRoleState::HandingOff
                })
                .filter_map(|role| doc.pending_standing_hand_off(role.role, &role.scope_item_id))
                .find(|pending| pending.to_chat_id == chat)
        })
    }

    /// Read-only precheck of a hand-off launch against the standing role
    /// `from` holds. `to_space` stands in for a successor not yet created.
    pub fn check_standing_role_hand_off(&self, from: &str, to: &str, to_space: Option<&str>) -> Result<(), String> {
        self.read(|doc| doc.check_standing_role_hand_off(from, to, to_space))
    }

    /// If `from` holds a standing role, hand the role to `to` (archiving and
    /// hiding `from`). `Ok(None)` when `from` holds no role, so ordinary
    /// hand-offs are untouched. A replay returns the same role; a source
    /// already replaced by a different chat is an error.
    pub fn rotate_standing_role_for_chat(&self, from: &str, to: &str) -> Result<Option<mast_proto::StandingRole>, String> {
        self.mutate(|doc| doc.rotate_standing_role_for_chat(from, to))
    }

    pub(crate) fn rotate_standing_role_for_handoff(
        &self,
        from: &str,
        to: &str,
        operation: &str,
        manager_scope: Option<&str>,
    ) -> Result<Option<mast_proto::StandingRole>, String> {
        self.mutate(|doc| {
            check_manager_handoff_reservation(doc, from, to, operation, manager_scope)?;
            doc.rotate_standing_role_for_chat(from, to)
        })
    }

    /// [`Self::rotate_standing_role_for_handoff`] for a Space Manager: the
    /// rotation commits only while `from` still holds the Space's role and
    /// the reservation `operation` made for `to`.
    pub(crate) fn rotate_space_manager_for_handoff(
        &self,
        from: &str,
        to: &str,
        operation: &str,
        space_id: &str,
    ) -> Result<Option<mast_proto::StandingRole>, String> {
        self.mutate(|doc| {
            check_standing_handoff_reservation(doc, mast_proto::StandingRoleKind::SpaceManager, from, to, operation, space_id)?;
            doc.rotate_standing_role_for_chat(from, to)
        })
    }

    pub(crate) fn hand_off_recorded(&self, from: &str, to: &str) -> bool {
        self.read(|doc| doc.hand_off_recorded(from, to))
    }

    pub(crate) fn completed_user_hand_off_to(
        &self,
        from: &str,
        requested: &str,
        device: &str,
        space: &str,
        archive: Option<bool>,
    ) -> Option<String> {
        self.read(|doc| {
            let successor = doc.completed_user_hand_off_to(from, requested)?;
            let chat = doc.chat(&successor).ok().flatten()?;
            let row = doc.row(mast_doc::KIND_CHATS, &successor)?;
            (row.fields
                .get("userHandOffArchive")
                .and_then(serde_json::Value::as_bool)
                == archive
                && chat.device_id == device
                && chat.space_id.as_deref() == Some(space)
                && chat.scheduled_task_info.is_none())
            .then_some(successor)
        })
    }

    pub(crate) fn completed_hand_off_retry_operation(
        &self,
        from: &str,
        requested: &str,
    ) -> Option<String> {
        self.read(|doc| {
            let successor = doc.completed_user_hand_off_to(from, requested)?;
            if successor == requested {
                return None;
            }
            let row = doc.row(mast_doc::KIND_CHATS, &successor)?;
            row.fields
                .get("userHandOffOperationId")?
                .as_str()
                .map(str::to_owned)
        })
    }

    #[allow(clippy::too_many_arguments)]
    pub(crate) fn complete_user_chat_hand_off(
        &self,
        from: &str,
        to: &str,
        requested: &str,
        operation_id: &str,
        archive: Option<bool>,
        automatic: bool,
        manager_scope: Option<&str>,
    ) -> Result<(), String> {
        self.mutate(|doc| {
            check_manager_handoff_reservation(doc, from, to, operation_id, manager_scope)?;
            doc.complete_user_chat_hand_off(from, to, requested, operation_id, archive, automatic)
        })
    }

    /// Every durable PR linked to this chat. Independent link rows are
    /// authoritative; the legacy single-value slot is folded in as a fallback
    /// so pre-migration chats immediately read as a one-element collection.
    pub fn chat_pr_links(&self, chat_id: &str) -> Result<Vec<ChatPrLink>, EngineError> {
        Ok(self.read(|doc| effective_chat_pr_links(doc, chat_id))?)
    }

    /// The chat's diff-target row, `None` when it never bound one.
    pub fn chat_diff_targets(
        &self,
        chat_id: &str,
    ) -> Result<Option<mast_proto::ChatDiffTargetsRow>, EngineError> {
        Ok(self.read(|doc| doc.chat_diff_targets(chat_id)))
    }

    /// Every decodable diff-target row (diff-sync reads this each pass).
    pub fn all_chat_diff_targets(
        &self,
    ) -> Result<Vec<mast_proto::ChatDiffTargetsRow>, EngineError> {
        Ok(self.read(|doc| doc.all_chat_diff_targets()))
    }

    /// Read-modify-write of one chat's diff-target row inside a single
    /// registry mutation. `f` sees the stored row (or an empty one); the row
    /// is written, with a fresh `updatedAt`, only when `f` changed it.
    /// Returns whether a write happened (`false` too when the chat row is
    /// gone).
    pub fn update_chat_diff_targets(
        &self,
        chat_id: &str,
        f: impl FnOnce(&mut mast_proto::ChatDiffTargetsRow),
    ) -> Result<bool, EngineError> {
        Ok(self.mutate(|doc| -> Result<bool, mast_doc::DocError> {
            if doc.chat(chat_id)?.is_none() {
                return Ok(false);
            }
            let before =
                doc.chat_diff_targets(chat_id)
                    .unwrap_or_else(|| mast_proto::ChatDiffTargetsRow {
                        chat_id: chat_id.to_owned(),
                        ..Default::default()
                    });
            let mut after = before.clone();
            f(&mut after);
            after.chat_id = chat_id.to_owned();
            if after == before {
                return Ok(false);
            }
            after.updated_at = now_ms();
            doc.put_chat_diff_targets(&after)
        })?)
    }

    pub fn commit_provenance(&self, sha: &str) -> Option<mast_proto::CommitProvenance> {
        self.read(|doc| doc.commit_provenance(sha))
    }

    pub fn put_commit_provenance(
        &self,
        record: &mast_proto::CommitProvenance,
    ) -> Result<bool, EngineError> {
        Ok(self.mutate(|doc| doc.put_commit_provenance(record))?)
    }

    /// Write `records` in one registry mutation (first writer wins per sha),
    /// then prune `repo_id` past its cap. Returns how many rows were new.
    pub fn put_commit_provenance_batch(
        &self,
        records: &[mast_proto::CommitProvenance],
        repo_id: &str,
    ) -> Result<usize, EngineError> {
        Ok(self.mutate(|doc| -> Result<usize, mast_doc::DocError> {
            let mut written = 0;
            for record in records {
                if doc.put_commit_provenance(record)? {
                    written += 1;
                }
            }
            if written > 0 {
                doc.prune_commit_provenance(repo_id);
            }
            Ok(written)
        })?)
    }

    fn local_approval_ledger(&self) -> Option<&Mutex<LocalApprovalHistory>> {
        self.is_local_authority().then_some(self.inner.approval_ledger.as_ref()).flatten()
    }

    pub(crate) fn supports_approval_history(&self) -> bool {
        self.local_approval_ledger().is_some()
    }

    pub fn approval_ledger(&self, space_id: &str) -> Vec<mast_proto::ApprovalLedgerEntry> {
        let Some(ledger) = self.local_approval_ledger() else { return Vec::new() };
        if let Err(error) = self.commit_approval_ledger(false, |ledger| ledger.prune(space_id, now_ms())) {
            tracing::warn!(%error, "approval history could not be pruned");
        }
        lock(ledger).ledger.list(space_id)
    }

    pub fn has_approval_ledger_record(&self, chat_id: &str, request_id: &str) -> bool {
        let Some(ledger) = self.local_approval_ledger() else { return false };
        let Some(space_id) = self.chat(chat_id).ok().flatten().and_then(|chat| chat.space_id) else { return false };
        if let Err(error) = self.commit_approval_ledger(false, |ledger| ledger.prune(&space_id, now_ms())) {
            tracing::warn!(%error, "approval history could not be pruned");
        }
        lock(ledger).ledger.contains(chat_id, request_id)
    }

    pub fn record_approval_ledger(&self, inputs: &[ApprovalLedgerInput<'_>]) -> Result<bool, EngineError> {
        self.write_approval_ledger(inputs, None, false)
    }

    /// A delivered reply cannot be undone. Keep its decision visible and
    /// retry an unsuccessful snapshot save on the next history access.
    pub(crate) fn record_delivered_approval_ledger(&self, inputs: &[ApprovalLedgerInput<'_>]) -> Result<bool, EngineError> {
        self.write_approval_ledger(inputs, None, true)
    }

    pub(crate) fn command_denial(&self, chat_id: &str, request_id: &str) -> Option<mast_doc::approval_ledger::CommandDenial> {
        lock(self.local_approval_ledger()?).ledger.command_denial(chat_id, request_id, now_ms())
    }

    pub(crate) fn record_command_denial(&self, input: ApprovalLedgerInput<'_>, denial: mast_doc::approval_ledger::CommandDenial) -> Result<bool, EngineError> {
        let row_id = approval_ledger_row_id(input.chat_id, input.request_id);
        self.write_approval_ledger(&[input], Some((row_id, denial)), false)
    }

    fn write_approval_ledger(
        &self,
        inputs: &[ApprovalLedgerInput<'_>],
        denial: Option<(String, mast_doc::approval_ledger::CommandDenial)>,
        keep_on_save_failure: bool,
    ) -> Result<bool, EngineError> {
        if self.local_approval_ledger().is_none() || inputs.is_empty() { return Ok(false); }
        let now = now_ms();
        let rows = self.read(|doc| -> Result<Vec<_>, mast_doc::DocError> {
            let mut rows = Vec::new();
            for input in inputs {
                let Some(chat) = doc.chat(input.chat_id)? else { continue };
                if chat.device_id != doc.device_id() { continue; }
                let Some(space_id) = chat.space_id.filter(|space_id| !space_id.is_empty()) else { continue };
                let command = redact_ledger_text(input.command, mast_proto::MAX_LEDGER_COMMAND_CHARS);
                let decided = input.decided.as_ref();
                rows.push(mast_proto::ApprovalLedgerEntry {
                    id: approval_ledger_row_id(input.chat_id, input.request_id),
                    work_item_id: doc.chat_assigned_work_item(input.chat_id, &space_id),
                    space_id,
                    chat_id: input.chat_id.to_owned(),
                    request_id: input.request_id.to_owned(),
                    redacted: command != input.command,
                    command,
                    cwd: input.cwd.map(|cwd| redact_ledger_text(cwd, 1024)),
                    harness: redact_ledger_text(&input.harness, 128),
                    model: chat.actual_model.or_else(|| chat.config.and_then(|config| config.model))
                        .map(|model| redact_ledger_text(&model, 256)),
                    source: input.source,
                    requested_at: now,
                    decided_at: decided.map(|_| now),
                    decision: decided.map_or(mast_proto::LedgerDecision::Pending, |(decision, _, _)| *decision),
                    decider: decided.map(|(_, decider, _)| *decider),
                    rule_id: decided.and_then(|(_, _, rule)| rule.as_deref())
                        .map(|rule| redact_ledger_text(rule, mast_proto::MAX_LEDGER_COMMAND_CHARS)),
                });
            }
            Ok(rows)
        })?;
        self.commit_approval_ledger(keep_on_save_failure, |ledger| {
            let mut changed = ledger.prune_command_denials(now);
            if let Some((row_id, denial)) = denial {
                ledger.remember_command_denial(row_id, denial);
                changed = true;
            }
            for row in rows {
                let space_id = row.space_id.clone();
                changed |= ledger.prune(&space_id, now);
                changed |= ledger.write(row);
                changed |= ledger.prune(&space_id, now);
            }
            changed
        })
    }

    pub fn cancel_approval_ledger(&self, chat_id: &str, request_id: &str) {
        if self.local_approval_ledger().is_none() { return; }
        let space_id = self.chat(chat_id).ok().flatten().and_then(|chat| chat.space_id);
        let now = now_ms();
        // Teardown cannot keep the resolver alive.
        if let Err(error) = self.commit_approval_ledger(true, |ledger| {
            let cancelled = ledger.cancel(chat_id, request_id, now);
            let pruned = space_id.as_deref().is_some_and(|id| ledger.prune(id, now));
            cancelled || pruned
        }) {
            tracing::warn!(%error, "approval history could not record cancellation");
        }
    }

    fn commit_approval_ledger(&self, keep_on_save_failure: bool, write: impl FnOnce(&mut ApprovalLedger) -> bool) -> Result<bool, EngineError> {
        let Some(ledger) = self.local_approval_ledger() else { return Ok(false) };
        let mut history = lock(ledger);
        let mut next = history.ledger.clone();
        let changed = write(&mut next);
        if !changed && !history.pending_save { return Ok(false); }
        if let Err(error) = self.save_approval_ledger(&next) {
            if keep_on_save_failure && changed {
                history.ledger = next;
                history.pending_save = true;
            }
            return Err(error);
        }
        history.ledger = next;
        history.pending_save = false;
        Ok(changed)
    }

    fn save_approval_ledger(&self, ledger: &ApprovalLedger) -> Result<(), EngineError> {
        let bytes = serde_json::to_vec(ledger).map_err(mast_doc::DocError::from)?;
        self.inner.store.save_snapshot(LOCAL_APPROVAL_LEDGER_ID, &bytes)?;
        Ok(())
    }

    pub fn diff_review_state(&self, target: &str) -> Result<Option<mast_proto::DiffReviewState>, EngineError> {
        Ok(self.read(|doc| doc.diff_review_state(target)))
    }

    pub fn review_drafts(&self, target: &str) -> Vec<mast_proto::ReviewDraft> {
        self.read(|doc| doc.review_drafts(target))
    }

    pub fn dismissed_review_suggestions(&self, target: &str) -> Vec<String> {
        self.read(|doc| doc.dismissed_review_suggestions(target))
    }

    pub fn dismiss_review_suggestion(&self, target: &str, suggestion: &str) -> Result<bool, EngineError> {
        Ok(self.mutate(|doc| doc.dismiss_review_suggestion(target, suggestion))?)
    }

    pub fn accept_review_suggestion(&self, draft: &mast_proto::ReviewDraft, suggestion: &str) -> Result<bool, EngineError> {
        Ok(self.mutate(|doc| doc.accept_review_suggestion(draft, suggestion))?)
    }

    /// The target's marker nonce, created and made durable before anything is posted so a
    /// crash right after the POST still finds the review on restart.
    pub fn ensure_review_nonce(&self, target: &str) -> Result<String, EngineError> {
        if let Some(existing) = self.read(|doc| doc.review_nonce(target)) {
            return Ok(existing);
        }
        let candidate = uuid::Uuid::new_v4().to_string();
        let nonce = self.mutate(|doc| doc.ensure_review_nonce(target, &candidate))?;
        self.inner.persist_snapshot()?;
        Ok(nonce)
    }

    /// Compare-and-set: start a new marker only if the stored one is still `expected`.
    pub fn renew_review_nonce(&self, target: &str, expected: &str) -> Result<String, EngineError> {
        let candidate = uuid::Uuid::new_v4().to_string();
        let nonce = self.mutate(|doc| doc.renew_review_nonce(target, expected, &candidate))?;
        self.inner.persist_snapshot()?;
        Ok(nonce)
    }

    /// Save the comments about to be posted under `nonce`, durably, before the POST.
    pub fn save_review_attempt(&self, target: &str, nonce: &str, comments: &[mast_proto::SubmitReviewComment]) -> Result<(), EngineError> {
        self.mutate(|doc| doc.save_review_attempt(target, nonce, comments))?;
        self.inner.persist_snapshot()?;
        Ok(())
    }

    pub fn posted_reviews(&self, target: &str) -> Vec<mast_proto::PostedReview> {
        self.read(|doc| doc.posted_reviews(target))
    }

    pub fn record_posted_review(&self, target: &str, review: &mast_proto::PostedReview, consume_nonce: bool) -> Result<mast_doc::registry::PostedRecord, EngineError> {
        Ok(self.mutate(|doc| doc.record_posted_review(target, review, consume_nonce))?)
    }

    pub fn put_review_drafts(&self, target: &str, drafts: &[mast_proto::ReviewDraft]) -> Result<bool, EngineError> {
        Ok(self.mutate(|doc| doc.put_review_drafts(target, drafts))?)
    }

    pub fn update_review_drafts(&self, target: &str, before: &[mast_proto::ReviewDraft], drafts: &[mast_proto::ReviewDraft]) -> Result<bool, EngineError> {
        Ok(self.mutate(|doc| doc.update_review_drafts(target, before, drafts))?)
    }

    /// Initialize PR marks from a branch once, under the workspace lock.
    pub fn inherit_diff_review_state(&self, target: &str, branch: &str) -> Result<Option<mast_proto::DiffReviewState>, EngineError> {
        Ok(self.mutate(|doc| {
            if let Some(state) = doc.diff_review_state(target) {
                return Ok(Some(state));
            }
            let Some(mut state) = doc.diff_review_state(branch) else {
                return Ok(None);
            };
            state.target = target.to_owned();
            state.viewed_files.clear();
            doc.put_diff_review_state(&state)?;
            Ok::<_, mast_doc::DocError>(Some(state))
        })?)
    }

    pub fn put_diff_review_state(&self, state: &mast_proto::DiffReviewState) -> Result<bool, EngineError> {
        Ok(self.mutate(|doc| doc.put_diff_review_state(state))?)
    }

    pub fn update_diff_review_state(&self, update: &mast_proto::DiffReviewUpdate) -> Result<bool, EngineError> {
        Ok(self.mutate(|doc| doc.update_diff_review_state(&update.before, &update.after))?)
    }

    pub fn delete_diff_review_state(&self, target: &str) -> Result<bool, EngineError> {
        Ok(self.mutate(|doc| Ok::<_, mast_doc::DocError>(doc.delete_diff_review_state(target)))?)
    }

    pub fn read_devices(&self) -> Result<Vec<Device>, EngineError> {
        Ok(self.read(|doc| doc.read_devices())?)
    }

    #[track_caller]
    pub fn read_sessions(&self) -> Result<Vec<Session>, EngineError> {
        Ok(self.read(|doc| doc.read_sessions())?)
    }

    #[track_caller]
    pub fn session(&self, chat_id: &str) -> Option<Session> {
        self.read(|doc| doc.session(chat_id))
    }

    pub fn change_sidebar_pin(
        &self,
        change: &mast_proto::SidebarPinChange,
    ) -> Result<(), EngineError> {
        let synced = self.sync_status().is_some_and(|status| status.synced);
        self.mutate(|doc| {
            if self.edge_expected() && !synced && doc.sidebar_preferences().is_none() {
                return Err(EngineError::Other("Pins are still syncing".into()));
            }
            Ok(doc.change_sidebar_pin(change)?)
        })?;
        if matches!(
            change,
            mast_proto::SidebarPinChange::Section {
                change: mast_proto::SidebarSectionChange::Import { .. }
            }
        ) {
            // The UI removes its legacy copy only after this acknowledgement.
            self.inner.persist_snapshot()?;
        }
        Ok(())
    }

    // ── Work Outline (registry rows; policy in `crate::work_outline`) ──────

    /// The registry change counter: bumped on every local mutation and every
    /// applied server frame. Composed watches (`WatchWorkOutline`) recompute
    /// from it.
    pub fn watch_changes(&self) -> watch::Receiver<u64> {
        self.inner.changed_tx.subscribe()
    }

    pub(crate) fn keep_user_mast_servers(&self, space_id: &str) -> bool {
        self.read(|doc| doc.keep_user_mast_servers(space_id))
    }

    /// Clone the Work Outline inputs of one Space under the registry lock;
    /// the caller materializes after the lock is released (the lock also
    /// guards sync-frame application).
    #[track_caller]
    pub fn work_outline_inputs(&self, space_id: &str) -> mast_doc::WorkOutlineInputs {
        let synced = self.registry_synced();
        self.read(|doc| doc.work_outline_inputs(space_id, synced))
    }

    /// Cheap change marker of the Work Outline inputs of one Space (see
    /// [`OutlineMarker`]). Equal markers ⇒ equal inputs; chat/session writes
    /// the outline cannot see (heartbeats, transcript appends, titles,
    /// message previews) leave it unchanged.
    #[track_caller]
    pub fn work_outline_inputs_marker(&self, space_id: &str) -> OutlineMarker {
        let synced = self.registry_synced();
        self.read(|doc| self.outline_marker(doc, space_id, synced))
    }

    /// The marker is the same for every Space today: the structure
    /// generation and the Chat fingerprint are both registry-wide (an
    /// outline reads items and Chats beyond its own Space).
    fn outline_marker(&self, doc: &RegistryDoc, _space_id: &str, synced: bool) -> OutlineMarker {
        // Each half is recomputed only when its own kind moved: session
        // heartbeats never re-decode the Chat rows.
        let memo = |slot: &mut Option<(u64, u64)>, kind: &str, compute: &dyn Fn() -> u64| {
            let generation = doc.kinds_generation(&[kind]);
            match *slot {
                Some((at, fingerprint)) if at == generation => fingerprint,
                _ => {
                    let fingerprint = compute();
                    *slot = Some((generation, fingerprint));
                    fingerprint
                }
            }
        };
        let fingerprint = {
            let mut memos = lock(&self.inner.outline_fingerprint);
            let chats = memo(&mut memos.chats, mast_doc::KIND_CHATS, &|| doc.work_outline_chat_fingerprint());
            let sessions = memo(&mut memos.sessions, mast_doc::KIND_SESSIONS, &|| doc.work_outline_session_fingerprint());
            chats.rotate_left(1) ^ sessions
        };
        (doc.work_outline_structure_generation(), fingerprint, synced)
    }

    /// [`Self::work_outline_inputs`] with the marker read under the same
    /// registry lock (so the marker never claims a newer state than the
    /// inputs hold).
    #[track_caller]
    pub fn work_outline_inputs_marked(
        &self,
        space_id: &str,
    ) -> (OutlineMarker, mast_doc::WorkOutlineInputs) {
        let synced = self.registry_synced();
        self.read(|doc| (self.outline_marker(doc, space_id, synced), doc.work_outline_inputs(space_id, synced)))
    }

    /// The materialized Work Outline of one Space, shared by every reader:
    /// recomputed only when the Space's inputs marker moved since the last
    /// materialization, and by one caller at a time. The marker is read under
    /// the same registry lock as the inputs it describes. Blocking: call it
    /// off the async runtime where a recompute would stall other tasks.
    pub fn work_outline_snapshot_marked(
        &self,
        space_id: &str,
    ) -> (OutlineMarker, Arc<mast_proto::WorkOutlineSnapshot>) {
        let slot = lock(&self.inner.outline_cache).entry(space_id.to_owned()).or_default().clone();
        let mut entry = lock(&slot);
        let synced = self.registry_synced();
        let known = entry.as_ref().map(|entry| (entry.inputs_generation, entry.marker));
        let (generation, marker, inputs) = self.read(|doc| {
            let generation = doc.work_outline_inputs_generation();
            if let Some((at, marker)) = known
                && at == generation
                && marker.2 == synced
            {
                return (generation, marker, None);
            }
            let marker = self.outline_marker(doc, space_id, synced);
            if known.is_some_and(|(_, known)| known == marker) {
                return (generation, marker, None);
            }
            (generation, marker, Some(doc.work_outline_inputs(space_id, synced)))
        });
        if let Some(cached) = entry.as_mut()
            && inputs.is_none()
        {
            crate::perf_probe::count("work_outline.cache_hit", 0);
            cached.inputs_generation = generation;
            return (marker, cached.snapshot.clone());
        }
        let snapshot = {
            let _span = crate::perf_probe::span("work_outline.materialize");
            // A miss always read inputs; the fallback is never taken.
            let inputs = inputs.unwrap_or_else(|| self.work_outline_inputs(space_id));
            Arc::new(mast_doc::materialize_work_outline(space_id, &inputs))
        };
        *entry = Some(OutlineCacheEntry { inputs_generation: generation, marker, snapshot: snapshot.clone() });
        (marker, snapshot)
    }

    /// [`Self::work_outline_snapshot_marked`] without the marker.
    pub fn work_outline_snapshot_shared(&self, space_id: &str) -> Arc<mast_proto::WorkOutlineSnapshot> {
        self.work_outline_snapshot_marked(space_id).1
    }

    /// Apply one Work Outline mutation as one registry write. On success the
    /// `ledger_keys` are queued to be claimed in the device-local
    /// processed-command ledger by the NEXT registry snapshot save, in the
    /// same SQLite transaction as the snapshot that contains this write
    /// (queued under the registry lock, so a snapshot holds the write iff it
    /// carries the marks). A crash before that save loses both the write and
    /// the marks, so a replay re-applies a write that never became durable;
    /// a crash after it keeps both, so a replay is refused.
    pub fn work_outline_mutate(
        &self,
        mutation: &mast_proto::WorkOutlineMutation,
        actor: &mast_proto::WorkOutlineActor,
        ledger_keys: &[String],
    ) -> Result<mast_proto::WorkOutlineMutateReply, mast_proto::WorkOutlineError> {
        self.work_outline_mutate_admin(mutation, actor, None, None, ledger_keys)
    }

    pub(crate) fn work_outline_inventory_create(
        &self,
        mutation: &mast_proto::WorkOutlineMutation,
        actor: &mast_proto::WorkOutlineActor,
        project_id: &str,
        ledger_keys: &[String],
    ) -> Result<mast_proto::WorkOutlineMutateReply, mast_proto::WorkOutlineError> {
        let mast_proto::WorkOutlineMutation::CreateWorkItem(params) = mutation else {
            return Err(mast_proto::WorkOutlineError::new(mast_proto::WorkOutlineErrorCode::Invalid, "Expected inventory creation"));
        };
        let synced = self.registry_synced();
        let now = Utc::now().timestamp_millis();
        self.mutate(|doc| {
            let snapshot = doc.work_outline_snapshot(&params.space_id, synced);
            let valid = snapshot.synced && snapshot.available && params.parent_work_item_id.as_deref().is_some_and(|parent|
                crate::project_document_inventory::valid_destination(&snapshot, project_id, parent));
            if !valid {
                return Err(mast_proto::WorkOutlineError::new(mast_proto::WorkOutlineErrorCode::Invalid, "Inventory destination is no longer in the live project"));
            }
            let reply = doc.apply_work_outline_mutation(mutation, actor, now)?;
            lock(&self.inner.pending_ledger_marks).extend(ledger_keys.iter().cloned());
            Ok(reply)
        })
    }

    /// Pin an automatically created checkout only if the item still has no
    /// configuration. The check and write share the registry lock.
    pub(crate) fn configure_worker_execution_if_absent(
        &self,
        params: &mast_proto::ConfigureExecutionParams,
        actor: &mast_proto::WorkOutlineActor,
    ) -> Result<bool, mast_proto::WorkOutlineError> {
        self.mutate(|doc| {
            if doc.row_state(mast_doc::registry::work_outline::KIND_EXECUTION_CONFIGURATIONS, &params.scope.row_id()) == mast_doc::RowState::Live {
                return Ok(false);
            }
            doc.apply_work_outline_mutation(
                &mast_proto::WorkOutlineMutation::ConfigureExecution(params.clone()),
                actor,
                Utc::now().timestamp_millis(),
            )?;
            Ok(true)
        })
    }

    /// Apply a prepared pack under one registry lock after validating it on a
    /// private copy. If a live write unexpectedly fails, compensate in reverse
    /// order while still holding the lock and report any compensation failures.
    /// Callers authorize the actor: the user, or an agent holding an admin grant.
    #[allow(clippy::too_many_arguments)] // flat parameters; a params struct would reshape every caller
    pub(crate) fn apply_workflow_pack_batch(
        &self,
        space_id: &str,
        pack: &mast_proto::workflow_pack::WorkflowPack,
        scopes: &[mast_proto::workflow_pack::WorkflowPackScopePreview],
        templates: &[mast_proto::workflow_pack::WorkflowPackTemplatePreview],
        operations: &[crate::workflow_pack::WorkflowPackMutationPair],
        actor: &mast_proto::WorkOutlineActor,
        admin_space: Option<&str>,
    ) -> Result<Vec<crate::workflow_pack::WorkflowPackMutationPair>, String> {
        if crate::work_outline::writes_disabled() {
            return Err("Work Outline changes are turned off on this device".into());
        }
        let synced = self.registry_synced();
        let now = Utc::now().timestamp_millis();
        self.mutate(|doc| {
            let snapshot = doc.work_outline_snapshot(space_id, synced);
            crate::workflow_pack::revalidate_import_preview(pack, &snapshot, scopes, templates)?;
            let bytes = doc.to_bytes().map_err(|error| error.to_string())?;
            let mut staged = RegistryDoc::from_bytes(&bytes, doc.device_id()).map_err(|error| error.to_string())?;
            for pair in operations {
                staged.with_admin_scope(admin_space, |scoped| scoped.apply_work_outline_mutation(&pair.forward, actor, now)).map_err(|error| error.to_wire_message())?;
            }
            // Do not apply a pack whose inverses cannot be guarded and run.
            for pair in operations.iter().rev() {
                let snapshot = staged.work_outline_snapshot(space_id, synced);
                crate::workflow_pack::guard_pair_undo(&snapshot, pair)?;
                staged.with_admin_scope(admin_space, |scoped| scoped.apply_work_outline_mutation(&pair.inverse, actor, now)).map_err(|error| error.to_wire_message())?;
            }
            let mut applied: Vec<crate::workflow_pack::WorkflowPackMutationPair> = Vec::new();
            for pair in operations {
                if let Err(error) = doc.with_admin_scope(admin_space, |scoped| scoped.apply_work_outline_mutation(&pair.forward, actor, now)) {
                    let mut failures = Vec::new();
                    for completed in applied.iter().rev() {
                        if let Err(undo_error) = doc.with_admin_scope(admin_space, |scoped| scoped.apply_work_outline_mutation(&completed.inverse, actor, now)) {
                            failures.push(undo_error.to_wire_message());
                        }
                    }
                    return Err(format!("{}; compensation failures: {}", error.to_wire_message(), failures.join(", ")));
                }
                applied.push(pair.clone());
            }
            Ok(applied)
        })
    }

    /// Validate inverses against a staged snapshot, then undo under one lock.
    pub(crate) fn undo_workflow_pack_batch(
        &self,
        space_id: &str,
        receipt: &[crate::workflow_pack::WorkflowPackMutationPair],
        actor: &mast_proto::WorkOutlineActor,
        admin_space: Option<&str>,
    ) -> Result<(), String> {
        if crate::work_outline::writes_disabled() {
            return Err("Work Outline changes are turned off on this device".into());
        }
        let synced = self.registry_synced();
        let now = Utc::now().timestamp_millis();
        self.mutate(|doc| {
            let bytes = doc.to_bytes().map_err(|error| error.to_string())?;
            let mut staged = RegistryDoc::from_bytes(&bytes, doc.device_id()).map_err(|error| error.to_string())?;
            for pair in receipt.iter().rev() {
                let snapshot = staged.work_outline_snapshot(space_id, synced);
                crate::workflow_pack::guard_pair_undo(&snapshot, pair)?;
                staged.with_admin_scope(admin_space, |scoped| scoped.apply_work_outline_mutation(&pair.inverse, actor, now)).map_err(|error| error.to_wire_message())?;
            }
            for pair in receipt.iter().rev() {
                doc.with_admin_scope(admin_space, |scoped| scoped.apply_work_outline_mutation(&pair.inverse, actor, now)).map_err(|error| error.to_wire_message())?;
            }
            Ok(())
        })
    }

    /// Run `f` on a scratch copy of the registry: nothing it does is written,
    /// synced or kept. Used to price a batch step by step before any write.
    pub fn stage<R>(&self, f: impl FnOnce(&mut RegistryDoc) -> R) -> Result<R, String> {
        let (bytes, device) = self.read(|doc| (doc.to_bytes(), doc.device_id().to_owned()));
        let bytes = bytes.map_err(|error| error.to_string())?;
        let mut staged = RegistryDoc::from_bytes(&bytes, &device).map_err(|error| error.to_string())?;
        Ok(f(&mut staged))
    }

    /// [`Self::work_outline_mutate`] for an agent holding a live admin grant
    /// on `admin_space` (the engine re-checks the grant per call).
    pub fn work_outline_mutate_admin(
        &self,
        mutation: &mast_proto::WorkOutlineMutation,
        actor: &mast_proto::WorkOutlineActor,
        admin_space: Option<&str>,
        guard: Option<&crate::work_outline::ManagerGuard>,
        ledger_keys: &[String],
    ) -> Result<mast_proto::WorkOutlineMutateReply, mast_proto::WorkOutlineError> {
        self.work_outline_mutate_admin_with_receipt(mutation, actor, admin_space, guard, ledger_keys).map(|(reply, _)| reply)
    }

    /// Wire the doc debt ledger the completion gate checks.
    pub(crate) fn set_doc_debt_gate(&self, store: Option<Arc<crate::living_docs::LivingDocStore>>) {
        *lock(&self.inner.doc_debt) = store;
    }

    pub(crate) fn work_outline_mutate_admin_with_receipt(
        &self, mutation: &mast_proto::WorkOutlineMutation, actor: &mast_proto::WorkOutlineActor,
        admin_space: Option<&str>, guard: Option<&crate::work_outline::ManagerGuard>, ledger_keys: &[String],
    ) -> Result<(mast_proto::WorkOutlineMutateReply, bool), mast_proto::WorkOutlineError> {
        let now = Utc::now().timestamp_millis();
        let synced = self.registry_synced();
        let mut prepared = mutation.clone();
        // Hashing reads the checkout, so it runs before the registry lock.
        let mut fresh_digest = None;
        let mut not_host_error = None;
        if let mast_proto::WorkOutlineMutation::SetApprovalRule(params) = &prepared
            && actor.kind == mast_proto::WorkOutlineActorKind::User
            && let Some(script) = params.rule.constraints.as_ref().and_then(|policy| policy.repository_executable.as_ref()) {
            let hosted = self.space(&params.space_id).ok().flatten().map(|space| space.device_id);
            if hosted.as_deref() != Some(self.inner.config.device_id.as_str()) {
                let host = hosted.and_then(|id| self.read_devices().ok()?.into_iter().find(|device| device.id == id).map(|device| device.name)).unwrap_or_else(|| "the device that hosts this Space".into());
                // Only a save that needs a fingerprint is refused; a toggle
                // that keeps the stored digest is fine from any device.
                not_host_error = Some(mast_proto::WorkOutlineError::new(mast_proto::WorkOutlineErrorCode::Invalid,
                    format!("Approve a repository executable on {host}; only the Space's host can fingerprint it")));
            }
            let scope = params.rule.cwd_scope.as_deref();
            if not_host_error.is_none() { fresh_digest = scope.and_then(|scope| crate::approval_commands::fingerprint_repository_executable(scope, &script.path)); }
        }
        // A user save of a rule still marked agent-made (Accepting a card) needs the host's
        // record of the proposal, whatever else the save changes. The Settings editor takes a
        // rule over by saving it as `user`, which is the user's own edit and is not checked.
        let vouched_rule = match &prepared {
            mast_proto::WorkOutlineMutation::SetApprovalRule(params)
                if actor.kind == mast_proto::WorkOutlineActorKind::User && params.rule.created_by.starts_with("agent:") => Some(params.clone()),
            _ => None,
        };
        let mut proposal_host_error = None;
        if let Some(params) = &vouched_rule {
            let hosted = self.space(&params.space_id).ok().flatten().map(|space| space.device_id);
            if hosted.as_deref() != Some(self.inner.config.device_id.as_str()) {
                let host = hosted.and_then(|id| self.read_devices().ok()?.into_iter().find(|device| device.id == id).map(|device| device.name)).unwrap_or_else(|| "the device that hosts this Space".into());
                proposal_host_error = Some(mast_proto::WorkOutlineError::new(mast_proto::WorkOutlineErrorCode::Invalid,
                    format!("Accept this rule on {host}; only the Space's host can check who proposed it")));
            }
        }
        self.mutate(|doc| {
            if let mast_proto::WorkOutlineMutation::SetApprovalRule(params) = &mut prepared
                && actor.kind == mast_proto::WorkOutlineActorKind::User
                && let Some(script) = params.rule.constraints.as_mut().and_then(|policy| policy.repository_executable.as_mut()) {
                let invalid = || mast_proto::WorkOutlineError::new(mast_proto::WorkOutlineErrorCode::Invalid, "Select an executable inside the checkout to approve it");
                let snapshot = doc.work_outline_snapshot(&params.space_id, synced);
                let previous = snapshot.space_settings.approval_rules.iter().find(|rule| rule.id == params.rule.id)
                    .and_then(|rule| rule.constraints.as_ref()).and_then(|policy| policy.repository_executable.as_ref());
                // An absent digest is an explicit save: pin the file as it is now.
                // A digest the rule already stores (a toggle) is kept; a new one
                // must match the file the user was shown.
                match script.sha256.as_deref() {
                    None => {
                        if let Some(error) = not_host_error.clone() { return Err(error); }
                        script.sha256 = Some(fresh_digest.clone().ok_or_else(invalid)?);
                    }
                    Some(sent) if previous.is_some_and(|existing| existing.path == script.path && existing.sha256.as_deref() == Some(sent)) => {}
                    Some(sent) if fresh_digest.as_deref() == Some(sent) => {}
                    Some(_) => return Err(not_host_error.clone().unwrap_or_else(invalid)),
                }
            }
            // After the digest checks above, so a wrong digest still reports itself. Saving an
            // agent-made rule again with only its toggle changed needs no proposal.
            if let (Some(params), mast_proto::WorkOutlineMutation::SetApprovalRule(saved)) = (&vouched_rule, &prepared) {
                let snapshot = doc.work_outline_snapshot(&params.space_id, synced);
                let unchanged = snapshot.space_settings.approval_rules.iter().find(|rule| rule.id == saved.rule.id)
                    .is_some_and(|existing| crate::approval_proposals::same_material(existing, &saved.rule));
                if !unchanged {
                    if let Some(error) = proposal_host_error.clone() { return Err(error); }
                    let chat = saved.rule.created_by.strip_prefix("agent:").unwrap_or_default();
                    if !self.inner.approval_proposals.verify(&saved.rule.id, &saved.space_id, chat, &crate::approval_proposals::rule_fingerprint(&saved.rule), now) {
                        return Err(mast_proto::WorkOutlineError::new(mast_proto::WorkOutlineErrorCode::Invalid,
                            "This approval card was not made by the proposal tool, or its rule has changed since. Decline it and ask the agent to propose the rule again"));
                    }
                }
            }
            let debt_store = lock(&self.inner.doc_debt).clone();
            // Only a completion is gated: look at the status before building a snapshot.
            let completed = Some(mast_proto::WorkItemStatus::Completed);
            let gated_item = match &prepared {
                mast_proto::WorkOutlineMutation::UpdateWorkItem(params) if params.changes.status == completed => {
                    Some(params.work_item_id.as_str())
                }
                mast_proto::WorkOutlineMutation::CreateWorkItem(params) if params.status == completed => {
                    params.parent_work_item_id.as_deref()
                }
                _ => None,
            };
            if let (Some(store), Some(item)) = (debt_store, gated_item)
                && let Some(space) = doc.work_item_space(item) {
                let snapshot = doc.work_outline_snapshot(&space, synced);
                if let Some(refusal) = crate::living_docs::debt_gate::completion_refusal(&store, &snapshot, &prepared, actor) {
                    return Err(mast_proto::WorkOutlineError::new(mast_proto::WorkOutlineErrorCode::Invalid, refusal));
                }
            }
            let before = doc.work_outline_inputs_generation();
            let charge = match (guard, admin_space) {
                (Some(guard), Some(space)) => guard.verify(doc, space, synced)?,
                _ => 0,
            };
            let request_item = guard.and_then(|g| g.request_item.as_deref());
            let applied = doc.with_manager_request_item(request_item, |doc| {
                doc.with_admin_scope(admin_space, |doc| {
                    doc.apply_work_outline_mutation(&prepared, actor, now)
                })
            });
            // The charge was reserved by the guard before the write; a write
            // that did not commit gives it back.
            let reply = match applied {
                Ok(reply) => reply,
                Err(error) => {
                    if let Some(guard) = guard {
                        guard.refund(charge);
                    }
                    return Err(error);
                }
            };
            let changed = doc.work_outline_inputs_generation() != before;
            lock(&self.inner.pending_ledger_marks).extend(ledger_keys.iter().cloned());
            Ok((reply, changed))
        })
    }

    /// `keepInstructionSession` with this device's own delivery record
    /// (`kept`, see `SessionsEngine::kept_instruction_session`; `None` = use
    /// the reported Execution Session in the registry). Ledger keys as
    /// [`Self::work_outline_mutate`].
    pub fn work_outline_keep_session(
        &self,
        params: &mast_proto::KeepInstructionSessionParams,
        kept: Option<Option<mast_proto::InstructionRevisionPin>>,
        actor: &mast_proto::WorkOutlineActor,
        ledger_keys: &[String],
    ) -> Result<mast_proto::WorkOutlineMutateReply, mast_proto::WorkOutlineError> {
        let now = Utc::now().timestamp_millis();
        self.mutate(|doc| {
            let id = doc.keep_instruction_session(params, kept, actor, now)?;
            lock(&self.inner.pending_ledger_marks).extend(ledger_keys.iter().cloned());
            Ok(mast_proto::WorkOutlineMutateReply {
                application_id: Some(id),
                ..Default::default()
            })
        })
    }

    /// Whether an assignment row names a work item for `chat_id` (one row
    /// read; see `RegistryDoc::chat_has_item_assignment`).
    pub fn chat_has_item_assignment(&self, chat_id: &str) -> bool {
        self.read(|doc| doc.chat_has_item_assignment(chat_id))
    }

    /// The live work item `chat_id` is assigned to in `space_id` (the lookup
    /// the agent policy uses; one row read, no materialization).
    pub fn chat_assigned_work_item(&self, chat_id: &str, space_id: &str) -> Option<String> {
        self.read(|doc| doc.chat_assigned_work_item(chat_id, space_id))
    }

    /// Every live edit or remove proposal naming `instruction_id`, oldest
    /// first (the instruction-copy reconcile reads these).
    pub fn instruction_proposals_of(&self, instruction_id: &str) -> Vec<mast_proto::WorkItemInstructionProposalView> {
        self.read(|doc| doc.instruction_proposals_of(instruction_id))
    }

    pub(crate) fn chat_task_spec(&self, chat_id: &str, space_id: &str) -> Option<mast_proto::WorkItemTaskSpec> {
        self.read(|doc| doc.chat_task_spec(chat_id, space_id))
    }

    /// The effective (repaired) parent of a work item in `space_id`.
    pub fn effective_work_item_parent(&self, space_id: &str, work_item_id: &str) -> Option<String> {
        self.read(|doc| doc.effective_work_item_parent(space_id, work_item_id))
    }

    /// The Milestone 4 agent policy over the local replica (see
    /// `RegistryDoc::authorize_agent_mutation`).
    pub fn authorize_agent_work_outline(
        &self,
        chat_id: &str,
        mutation: &mast_proto::WorkOutlineMutation,
    ) -> Result<(), mast_proto::WorkOutlineError> {
        self.read(|doc| doc.authorize_agent_mutation(chat_id, mutation))
    }

    /// Whether the durable processed-command ledger holds `key` (a reserved
    /// `work-outline:` key; see `crate::work_outline`). Read errors count as
    /// "not processed": the doc-layer mutators are replay-safe on their own.
    pub fn ledger_holds(&self, key: &str) -> bool {
        self.inner.store.is_processed(key).unwrap_or(false)
    }

    pub fn ledger_find_prefix(&self, prefix: &str) -> Result<Option<String>, EngineError> {
        Ok(self.inner.store.processed_command_with_prefix(prefix)?)
    }

    pub(crate) fn ledger_unfinished(&self, prefix: &str) -> Result<Vec<String>, EngineError> {
        Ok(self.inner.store.unfinished_commands_with_prefix(prefix)?)
    }

    pub(crate) fn ledger_claim(&self, prefix: &str, suffix: &str) -> Result<bool, EngineError> {
        Ok(self.inner.store.claim_processed_prefix(prefix, suffix)?)
    }

    /// Claim `key` in the durable processed-command ledger now (its own
    /// SQLite write, not deferred to the next snapshot). `true` when this
    /// call inserted it. Used by the Work Outline launch workflow, whose
    /// steps span the registry and session docs.
    pub fn ledger_mark(&self, key: &str) -> Result<bool, EngineError> {
        Ok(self.inner.store.mark_processed(key)?)
    }

    /// Whether a registry row is absent, live, or tombstoned (rule R1).
    pub fn registry_row_state(&self, kind: &str, id: &str) -> mast_doc::RowState {
        self.read(|doc| doc.row_state(kind, id))
    }

    /// One overlay registry row with its clocks (diagnostics and tests).
    #[track_caller]
    pub fn registry_row(&self, kind: &str, id: &str) -> Option<mast_doc::RegistryRow> {
        self.read(|doc| doc.row(kind, id))
    }

    /// Unacked registry batches (diagnostics and tests).
    pub fn registry_pending_len(&self) -> usize {
        self.read(|doc| doc.pending_len())
    }

    /// Registry batches written since this host opened, settled or queued
    /// ("did that call write anything"; diagnostics and tests).
    pub fn registry_batches_written(&self) -> u64 {
        self.read(|doc| doc.batches_written())
    }

    pub fn set_friction_status(&self, space_id: &str, fingerprint: &str, status: mast_proto::FrictionStatus, item_id: Option<String>, promoted_at: Option<i64>) -> Result<mast_proto::FrictionReport, EngineError> {
        Ok(self.mutate(|doc| doc.set_friction_status(space_id, fingerprint, status, item_id, promoted_at))?)
    }

    /// Dismiss report `id` of `space_id`: one row lookup and one single-op
    /// batch under the registry lock (no scan of the Space's reports).
    pub fn dismiss_friction(&self, space_id: &str, id: &str, reason: &str, operation_id: &str) -> Result<mast_proto::FrictionReport, EngineError> {
        Ok(self.mutate(|doc| doc.dismiss_friction(space_id, id, reason, operation_id))?)
    }

    /// Ids of a Space's live friction reports, without decoding them.
    pub fn friction_report_ids(&self, space_id: &str) -> Vec<String> {
        self.read(|doc| doc.friction_report_ids(space_id))
    }

    /// Whether a chat of `space_id` has `parent` as its parent (no chat decode).
    pub fn has_child_chat_in_space(&self, parent: &str, space_id: &str) -> bool {
        self.read(|doc| doc.has_child_chat_in_space(parent, space_id))
    }

    pub fn record_friction(&self, report: mast_proto::FrictionReport) -> Result<mast_proto::FrictionReport, EngineError> {
        Ok(self.mutate(|doc| doc.record_friction(report))?)
    }

    /// Persist an audit record before an irreversible response is sent.
    pub fn record_friction_durable(&self, report: mast_proto::FrictionReport) -> Result<mast_proto::FrictionReport, EngineError> {
        let row = self.record_friction(report)?;
        self.inner.persist_snapshot()?;
        Ok(row)
    }

    pub fn import_friction(&self, report: mast_proto::FrictionReport, import_id: &str) -> Result<(mast_proto::FrictionReport, bool), EngineError> {
        Ok(self.mutate(|doc| doc.import_friction(report, import_id))?)
    }

    pub fn answer_friction_approval(&self, id: &str, answer: bool) -> Result<(), EngineError> {
        Ok(self.mutate(|doc| doc.answer_friction_approval(id, answer))?)
    }

    pub fn friction_reports(&self, space_id: &str) -> Vec<mast_proto::FrictionReport> {
        self.read(|doc| doc.friction_reports(space_id))
    }

    #[allow(clippy::too_many_arguments)] // flat parameters; a params struct would reshape every caller
    pub fn mast_friction_reports(&self, space_id: &str, kind: Option<mast_proto::FrictionKind>, status: Option<mast_proto::FrictionStatus>, since: Option<i64>, limit: usize, harness: Option<&str>, model: Option<&str>) -> Vec<mast_proto::FrictionReport> {
        let mut rows = self.read(|doc| doc.friction_report_candidates(kind, status, since, harness, model));
        rows.retain(|report| report.provenance.space_id == space_id || mast_proto::friction_is_about_mast(report));
        rows.sort_by(|a, b| b.last_seen.cmp(&a.last_seen).then_with(|| a.id.cmp(&b.id)));
        rows.truncate(limit.min(500));
        rows
    }

    // ── Planning artifacts (registry rows; policy in `crate::artifacts`) ──

    /// A live artifact row.
    pub fn artifact(&self, id: &str) -> Option<mast_proto::ArtifactView> {
        self.read(|doc| doc.artifact(id))
    }

    /// Every live artifact row (all Spaces).
    pub fn all_artifacts(&self) -> Vec<mast_proto::ArtifactView> {
        self.read(|doc| doc.all_artifacts())
    }

    /// Live artifacts of one Space, sorted.
    #[track_caller]
    pub fn artifacts_of_space(&self, space_id: &str) -> Vec<mast_proto::ArtifactView> {
        self.read(|doc| doc.artifacts_of_space(space_id))
    }

    pub(crate) fn project_document_inventories(&self, task_id: &str) -> Vec<mast_proto::project_document_inventory::DocumentationInventory> {
        self.read(|doc| doc.project_document_inventories(task_id))
    }

    pub(crate) fn visible_project_document_inventories(&self, space_id: &str, task_id: &str) -> Vec<mast_proto::project_document_inventory::DocumentationInventory> {
        self.read(|doc| {
            if doc.row_state(mast_doc::registry::KIND_SPACES, space_id) != mast_doc::registry::RowState::Live {
                Vec::new()
            } else {
                doc.project_document_inventories(task_id)
            }
        })
    }

    pub(crate) fn put_project_document_inventory(&self, space_id: &str, value: &mast_proto::project_document_inventory::DocumentationInventory) -> Result<bool, String> {
        self.mutate(|doc| {
            if doc.space(space_id).map_err(|error| error.to_string())?.is_none() {
                return Err("Project Space no longer exists".into());
            }
            let snapshot = doc.work_outline_snapshot(space_id, true);
            if !snapshot.items.iter().any(|item| item.id == value.project_id && item.is_project && item.archived_at.is_none()) {
                return Err("Project no longer exists".into());
            }
            doc.put_project_document_inventory(space_id, value).map_err(|error| error.to_string())
        })
    }

    /// The saved spec-orchestration state of a project.
    pub(crate) fn orchestration_state(&self, project_id: &str) -> Result<Option<mast_proto::OrchestrationState>, String> {
        self.read(|doc| doc.orchestration_state(project_id))
    }

    /// Save a project's spec-orchestration state. `false` when unchanged.
    pub(crate) fn put_orchestration_state(&self, value: &mast_proto::OrchestrationState) -> Result<bool, String> {
        self.mutate(|doc| doc.put_orchestration_state(value).map_err(|error| error.to_string()))
    }

    // ── Daily Briefing rows (chunked; see `mast_doc::registry::briefing_rows`) ──

    /// One briefing row; an error for a torn or unreadable row.
    pub fn briefing_row<T: serde::de::DeserializeOwned>(&self, kind: &str, id: &str) -> Result<Option<T>, String> {
        self.read(|doc| doc.briefing_row(kind, id))
    }

    /// Every live briefing row of `kind` whose index fields pass `filter`.
    pub fn briefing_rows<T: serde::de::DeserializeOwned>(
        &self,
        kind: &str,
        filter: impl Fn(&std::collections::BTreeMap<String, serde_json::Value>) -> bool,
    ) -> Vec<(String, Result<T, String>)> {
        self.read(|doc| doc.briefing_rows(kind, filter))
    }

    /// Ids of the live briefing rows of `kind` whose index fields pass `filter`.
    pub fn briefing_row_ids(
        &self,
        kind: &str,
        filter: impl Fn(&std::collections::BTreeMap<String, serde_json::Value>) -> bool,
    ) -> Vec<String> {
        self.read(|doc| doc.briefing_row_ids(kind, filter))
    }

    /// Write a briefing row. `false` when unchanged.
    pub(crate) fn put_briefing_row<T: serde::Serialize>(
        &self,
        kind: &str,
        id: &str,
        index: std::collections::BTreeMap<String, serde_json::Value>,
        value: &T,
    ) -> Result<bool, String> {
        if !self.briefing_writes_enabled() {
            return Err(BRIEFING_NOT_ENABLED.into());
        }
        self.mutate(|doc| doc.put_briefing_row(kind, id, index, value).map_err(|error| error.to_string()))
    }

    /// Delete a briefing row and its parts. `false` when it was not live,
    /// or while briefing writes are off.
    pub(crate) fn delete_briefing_row(&self, kind: &str, id: &str) -> bool {
        self.briefing_writes_enabled() && self.mutate(|doc| doc.delete_briefing_row(kind, id))
    }

    /// Whether this host writes briefing rows ([`BRIEFING_NOT_ENABLED`]).
    pub fn briefing_writes_enabled(&self) -> bool {
        self.inner.briefing_writes.load(std::sync::atomic::Ordering::Relaxed)
    }

    /// Turn briefing writes on or off for this host (tests run the writer
    /// before `briefing-v1` is advertised).
    #[cfg(test)]
    pub(crate) fn set_briefing_writes(&self, on: bool) {
        self.inner.briefing_writes.store(on, std::sync::atomic::Ordering::Relaxed);
    }

    /// Change marker of the briefing rows.
    pub fn briefing_generation(&self) -> u64 {
        self.read(|doc| doc.kinds_generation(mast_proto::briefing::BRIEFING_KINDS))
    }

    /// Change marker of the artifact rows.
    pub fn artifacts_generation(&self) -> u64 {
        self.read(|doc| doc.artifacts_generation())
    }

    /// Change marker of the work outline kinds (work items, Required Actions,
    /// planning artifacts): unchanged ⇒ nothing plan-question sync reads changed.
    pub fn work_outline_kinds_generation(&self) -> u64 {
        self.read(|doc| doc.work_outline_kinds_generation())
    }

    /// Inputs used by artifact question reconciliation: artifact content and
    /// answers, action requests, items, and the Space gate (by generation),
    /// plus a fingerprint of the chat fields it reads (id, Space, archived),
    /// so message previews and seen markers on chat rows cost no pass.
    pub fn artifact_question_generation(&self) -> (u64, u64) {
        self.read(|doc| {
            let others = doc.kinds_generation(&[
                mast_proto::artifacts::KIND_ARTIFACTS,
                "userActionRequests",
                "workItems",
                mast_doc::registry::KIND_SPACES,
            ]);
            // Hashing every chat (and cloning the overlay while a write is
            // pending) only when the chats kind moved since the last read.
            let chats = doc.kinds_generation(&[mast_doc::registry::KIND_CHATS]);
            let mut cached = self.inner.artifact_chat_fingerprint.lock().unwrap_or_else(|e| e.into_inner());
            let fingerprint = match *cached {
                Some((at, fingerprint)) if at == chats => fingerprint,
                _ => {
                    let fingerprint = doc.artifact_question_chat_fingerprint();
                    *cached = Some((chats, fingerprint));
                    fingerprint
                }
            };
            (others, fingerprint)
        })
    }

    /// The earlier trigger that watched the whole chats kind generation
    /// (every message preview moved it); only the load bench compares it.
    #[cfg(any(test, feature = "test-hooks"))]
    #[doc(hidden)]
    pub fn artifact_question_generation_by_chat_kind(&self) -> u64 {
        self.read(|doc| doc.kinds_generation(&[
            mast_proto::artifacts::KIND_ARTIFACTS,
            "userActionRequests",
            "workItems",
            mast_doc::registry::KIND_CHATS,
            mast_doc::registry::KIND_SPACES,
        ]))
    }

    /// Test seam: re-home a chat into another Space (the Space-repair write).
    #[cfg(any(test, feature = "test-hooks"))]
    #[doc(hidden)]
    pub fn set_chat_space_for_test(&self, chat_id: &str, space_id: &str) -> Result<bool, EngineError> {
        Ok(self.mutate(|doc| doc.set_chat_space(chat_id, space_id))?)
    }

    pub fn artifact_question_requests(&self, space_id: &str) -> Vec<mast_proto::UserActionRequestView> {
        self.read(|doc| doc.artifact_question_requests(space_id))
    }

    /// Per-kind markers for opt-in reconciliation diagnostics.
    pub fn outline_kind_generations(&self) -> Vec<(&'static str, u64)> {
        self.read(|doc| mast_doc::registry::work_outline::WORK_OUTLINE_KINDS.iter().copied()
            .chain(std::iter::once(mast_doc::registry::KIND_STANDING_ROLES))
            .map(|kind| (kind, doc.kinds_generation(&[kind])))
            .collect())
    }

    /// Change marker of the rows a role-less coordinator judgement reads:
    /// unchanged ⇒ an earlier "not a coordinator" verdict for the same turn
    /// still holds.
    pub fn coordinator_judgement_generation(&self) -> u64 {
        self.read(|doc| doc.coordinator_judgement_generation())
    }

    pub(crate) fn automatic_land_assignment(
        &self,
        worker: &str,
        space: &str,
    ) -> Option<(String, Option<String>)> {
        self.read(|doc| doc.automatic_land_assignment(worker, space))
    }

    pub(crate) fn completion_manager(&self, space: &str, item: &str) -> Option<String> {
        self.read(|doc| doc.completion_manager(space, item))
    }

    /// The automatic land path acquires the queue change lock first. Hold the
    /// registry only across the SQLite action, never across Git, dispatch
    /// records, launch, or notification delivery.
    pub(crate) fn commit_automatic_land<R>(
        &self,
        event: &crate::review_dispatch::CompletionEvent,
        write: impl FnOnce() -> Result<R, crate::merge_queue::MergeQueueError>,
    ) -> Result<R, crate::merge_queue::MergeQueueError> {
        use crate::merge_queue::MergeQueueError::Invalid;

        let doc = lock(&self.inner.reg);
        if !self.is_local_authority() {
            return Err(Invalid("automatic landing needs one authoritative engine".into()));
        }
        let live_here = |id: &str| {
            doc.chat(id).ok().flatten().filter(|chat| {
                !chat.archived && chat.device_id == self.device_id()
            })
        };
        if !live_here(&event.worker_chat_id).is_some_and(|chat| {
            chat.space_id.as_deref() == Some(event.space_id.as_str())
        }) || !doc.automatic_land_assignment(&event.worker_chat_id, &event.space_id)
            .is_some_and(|(item, generation)| {
                item == event.work_item_id && generation == event.assignment_generation
            })
        {
            return Err(Invalid("the implementing worker or assignment changed before automatic landing".into()));
        }
        if live_here(&event.manager_chat_id).is_none()
            || doc.completion_manager(&event.space_id, &event.work_item_id).as_deref()
                != Some(event.manager_chat_id.as_str())
        {
            return Err(Invalid("the Manager changed before automatic landing".into()));
        }
        write()
    }

    /// Hold the registry lock across a Manager status file and row commit, so
    /// a hand-off cannot pass the authorization check before that write.
    pub(crate) fn commit_manager_status<R>(
        &self, item: &str, chat: &str, role_id: &str,
        write: impl FnOnce(&mut RegistryDoc) -> Result<R, String>,
    ) -> Result<R, String> {
        let result = {
            let mut doc = lock(&self.inner.reg);
            let held = doc.standing_role(mast_proto::StandingRoleKind::Manager, item);
            if !held.as_ref().is_some_and(|role| role.id == role_id && role.current_chat_id.as_deref() == Some(chat)) {
                return Err("the Manager role changed before the status was recorded".into());
            }
            let result = write(&mut doc)?;
            self.inner.settle_if_local(&mut doc);
            result
        };
        self.inner.bump_changed();
        if let Some(room) = lock(&self.inner.room).as_ref() { room.nudge(); }
        Ok(result)
    }

    /// Create or update one artifact row (returns the row as written).
    pub fn put_artifact(
        &self,
        view: &mast_proto::ArtifactView,
    ) -> Result<mast_proto::ArtifactView, EngineError> {
        Ok(self.mutate(|doc| doc.put_artifact(view))?)
    }

    /// Pin or unpin one artifact as its scope's plan (see
    /// `RegistryDoc::set_artifact_pin`).
    pub fn set_artifact_pin(
        &self,
        id: &str,
        pinned: bool,
    ) -> Result<Option<Vec<String>>, EngineError> {
        let now = Utc::now().timestamp_millis();
        Ok(self.mutate(|doc| doc.set_artifact_pin(id, pinned, now))?)
    }

    /// Replace an artifact's recorded question answers (see
    /// `RegistryDoc::set_artifact_answers`).
    pub fn set_artifact_answers(
        &self,
        id: &str,
        answers: &[mast_proto::ArtifactQuestionAnswer],
    ) -> Result<Option<Vec<mast_proto::ArtifactQuestionAnswer>>, EngineError> {
        let now = Utc::now().timestamp_millis();
        Ok(self.mutate(|doc| doc.set_artifact_answers(id, answers, now))?)
    }

    /// Atomically replace plan answers without truncating the batch.
    pub fn set_artifact_answers_exact(&self, id: &str, answers: &[mast_proto::ArtifactQuestionAnswer]) -> Result<bool, EngineError> {
        let now = Utc::now().timestamp_millis();
        Ok(self.mutate(|doc| doc.set_artifact_answers_exact(id, answers, now))?)
    }

    /// Atomically replace the decisions recorded on a decision sheet.
    pub fn set_artifact_decisions(
        &self,
        id: &str,
        decisions: &[mast_proto::decision_sheet::SheetDecision],
    ) -> Result<bool, EngineError> {
        let now = Utc::now().timestamp_millis();
        Ok(self.mutate(|doc| doc.set_artifact_decisions(id, decisions, now))?)
    }

    /// Replace an artifact's comments (see `RegistryDoc::set_artifact_comments`).
    pub fn set_artifact_comments(
        &self,
        id: &str,
        comments: &[mast_proto::ArtifactComment],
    ) -> Result<Option<Vec<mast_proto::ArtifactComment>>, EngineError> {
        let now = Utc::now().timestamp_millis();
        Ok(self.mutate(|doc| doc.set_artifact_comments(id, comments, now))?)
    }

    /// Record or clear an artifact's picked option (see
    /// `RegistryDoc::set_artifact_pick`).
    pub fn set_artifact_pick(
        &self,
        id: &str,
        pick: Option<&mast_proto::ArtifactOptionPick>,
    ) -> Result<Option<()>, EngineError> {
        let now = Utc::now().timestamp_millis();
        Ok(self.mutate(|doc| doc.set_artifact_pick(id, pick, now))?)
    }

    /// Whether a Space has the Linear integration turned on.
    pub fn space_linear_enabled(&self, space_id: &str) -> bool {
        self.read(|doc| doc.space_linear_enabled(space_id))
    }

    /// The account selected by a Space, including disabled Spaces.
    pub fn space_linear_account_id(&self, space_id: &str) -> Option<String> {
        self.read(|doc| doc.space_linear_account_id(space_id))
    }

    /// The account selected by an enabled Space, or `None` if disabled.
    pub fn space_linear_account(&self, space_id: &str) -> Option<Option<String>> {
        self.read(|doc| doc.space_linear_account(space_id))
    }

    /// Live Spaces with Linear turned on.
    pub fn linear_enabled_space_ids(&self) -> Vec<String> {
        self.read(|doc| doc.linear_enabled_space_ids())
    }

    /// Live Spaces with a linked Linear item (sorted).
    pub fn linear_assigned_space_ids(&self) -> Vec<String> {
        self.read(|doc| doc.linear_assigned_space_ids())
    }

    /// Live Spaces with a PR review sync destination (sorted).
    pub fn pr_review_sync_space_ids(&self) -> Vec<String> {
        self.read(|doc| doc.pr_review_sync_space_ids())
    }

    /// The Space of a live work item (overlay view).
    pub fn work_item_space(&self, work_item_id: &str) -> Option<String> {
        self.read(|doc| doc.work_item_space(work_item_id))
    }

    pub(crate) fn work_item_has_explicit_coordination(&self, id: &str) -> bool {
        self.registry_row(mast_doc::work_outline::KIND_WORK_ITEMS, id)
            .is_some_and(|row| row.fields.get("coordination").is_some_and(|mode| !mode.is_null()))
    }

    pub(crate) fn validate_project_coordination(&self, item_id: &str, mode: mast_proto::ProjectCoordination) -> Result<(), mast_proto::WorkOutlineError> {
        self.read(|doc| doc.validate_project_coordination(item_id, mode))
    }

    pub(crate) fn coordination_approval(&self, id: &str) -> Option<mast_proto::UserActionRequestView> {
        self.read(|doc| doc.user_action_request(id))
    }

    pub(crate) fn prepare_launch_instruction_revision(
        &self,
        params: &mast_proto::CreateInstructionRevisionParams,
    ) -> Result<mast_proto::InstructionRevisionBody, mast_proto::WorkOutlineError> {
        self.read(|doc| doc.instruction_revision_body(params, crate::now_ms()))
    }

    pub(crate) fn save_launch_instruction_revision(
        &self,
        params: &mast_proto::CreateInstructionRevisionParams,
        actor: &mast_proto::WorkOutlineActor,
        body: mast_proto::InstructionRevisionBody,
    ) -> Result<String, mast_proto::WorkOutlineError> {
        self.mutate(|doc| doc.save_instruction_revision(params, actor, crate::now_ms(), Some(body)))
    }

    /// A live instruction revision with its integrity verified.
    pub fn instruction_revision(
        &self,
        revision_id: &str,
    ) -> Option<mast_proto::InstructionRevisionView> {
        self.read(|doc| doc.instruction_revision(revision_id))
    }

    /// The Chat's selected instruction revision (latest accepted application
    /// by `(appliedHlc, id)` whose revision is intact).
    pub fn selected_instruction_revision(
        &self,
        chat_id: &str,
    ) -> Option<mast_proto::InstructionRevisionPin> {
        self.read(|doc| doc.selected_instruction_revision(chat_id))
    }

    /// Whole-row resolution of an execution scope from the local replica
    /// (Milestone 3; pure, no filesystem).
    pub fn resolve_execution(
        &self,
        scope: &mast_proto::ExecutionScope,
    ) -> Result<mast_proto::ResolvedExecutionConfiguration, mast_proto::WorkOutlineError> {
        self.read(|doc| doc.resolve_execution(scope))
    }

    /// The Chat's captured execution binding, if any (Milestone 3).
    pub fn chat_execution_binding(
        &self,
        chat_id: &str,
    ) -> Option<mast_proto::ChatExecutionBindingView> {
        self.read(|doc| doc.chat_execution_binding(chat_id))
    }

    /// The Chat's binding row as a gate reads it: a row that exists but
    /// does not decode is bound-and-invalid, never unbound.
    pub fn chat_execution_binding_state(
        &self,
        chat_id: &str,
    ) -> mast_proto::ChatExecutionBindingState {
        self.read(|doc| doc.chat_execution_binding_state(chat_id))
    }

    /// Gate read of a Chat's binding: `Ok(None)` unbound, `Ok(Some)` bound,
    /// and an `execution-scope:configInvalid` rejection for a malformed row.
    pub fn checked_chat_execution_binding(
        &self,
        chat_id: &str,
    ) -> Result<Option<mast_proto::ChatExecutionBindingView>, EngineError> {
        self.chat_execution_binding_state(chat_id)
            .checked()
            .map_err(|error| {
                EngineError::Other(crate::execution_scope::rejection_message(&[error]))
            })
    }

    /// Every captured execution binding, by Chat id (Milestone 3).
    pub fn chat_execution_bindings(
        &self,
    ) -> std::collections::HashMap<String, mast_proto::ChatExecutionBindingView> {
        self.read(|doc| doc.chat_execution_bindings())
            .into_iter()
            .map(|binding| (binding.chat_id.clone(), binding))
            .collect()
    }

    /// Capture the configuration a Chat launches with (create-if-absent,
    /// keyed by Chat id; see `RegistryDoc::capture_chat_execution_binding`).
    /// An identical replay writes nothing and does not bump the change
    /// counter. Returns whether a write was enqueued.
    pub fn capture_chat_execution_binding(
        &self,
        chat_id: &str,
        resolved: &mast_proto::ResolvedExecutionConfiguration,
        operation_id: &str,
        actor: &mast_proto::WorkOutlineActor,
    ) -> Result<bool, mast_proto::WorkOutlineError> {
        let now = Utc::now().timestamp_millis();
        // Dry run under the read lock first: `mutate` always bumps the
        // change counter, which a replay must not do.
        let replay = self.read(|doc| {
            doc.chat_execution_binding(chat_id).is_some_and(|binding| {
                binding.operation_id.as_deref() == Some(operation_id)
                    && binding.resolved == *resolved
            })
        });
        if replay {
            return Ok(false);
        }
        self.mutate(|doc| {
            doc.capture_chat_execution_binding(chat_id, resolved, operation_id, actor, now)
        })
    }

    /// Record what an Execution Session received on this host's session-status
    /// row (`executionSession`, contract 5.6). Idempotent: an equal report
    /// writes nothing (and does not bump the change counter). Returns whether
    /// a write was enqueued.
    pub fn report_execution_session(
        &self,
        chat_id: &str,
        report: &mast_proto::ExecutionSessionReport,
    ) -> bool {
        let unchanged = self.read(|doc| {
            doc.row(mast_doc::KIND_SESSIONS, chat_id)
                .is_some_and(|row| {
                    !row.deleted
                        && row.fields.get("executionSession")
                            == serde_json::to_value(report).ok().as_ref()
                })
        });
        if unchanged {
            return false;
        }
        let now = Utc::now().timestamp_millis();
        match self.mutate(|doc| doc.report_execution_session(chat_id, report, now)) {
            Ok(written) => written,
            Err(err) => {
                tracing::warn!(chat = %chat_id, error = %err, "execution session report failed");
                false
            }
        }
    }

    /// Tombstone outline rows whose Space is gone. Destructive on a stale
    /// view: callers gate on [`Self::registry_synced`].
    pub fn sweep_work_outline_orphans(&self) -> usize {
        // Read first: `mutate` always bumps the change counter (registry
        // publish, snapshot write, watch recompute), so the 120 s sweep must
        // not take that path when there is nothing to delete.
        if self.read(|doc| doc.work_outline_orphans().is_empty() && doc.project_document_inventory_orphans().is_empty()) {
            return 0;
        }
        self.mutate(|doc| doc.sweep_work_outline_orphans() + doc.sweep_project_document_inventory_orphans())
    }

    /// Re-home a chat whose Space is gone when its cwd is a worktree whose
    /// home Space exists: a chat created in a worktree Space while it was
    /// being folded belongs where the fold sent the rest. Never creates a
    /// Space, so a Space the user deleted stays deleted. `false` (nothing
    /// written) for any other chat.
    pub fn rehome_worktree_chat(&self, chat: &Chat) -> bool {
        let Some(cwd) = chat.cwd.as_deref() else {
            return false;
        };
        if worktree_home_origin(std::path::Path::new(cwd)).is_none() {
            return false;
        }
        let result = self
            .read(|doc| doc.read_spaces())
            .map_err(EngineError::from)
            .and_then(
                |spaces| match space_home(&spaces, &self.inner.config.device_id, cwd) {
                    SpaceHome::Existing(space) => {
                        Ok(self.mutate(|doc| doc.set_chat_space(&chat.id, &space))?)
                    }
                    SpaceHome::New(_) => Ok(false),
                },
            );
        match result {
            Ok(written) => written,
            Err(err) => {
                tracing::warn!(chat = %chat.id, error = %err, "worktree chat re-home failed");
                false
            }
        }
    }

    /// Fold this device's Spaces that sit on a linked worktree into the Space
    /// of the checkout the worktree came from ([`space_home`], created when
    /// none exists): their chats move over and the emptied Space is deleted.
    /// Spaces that aren't [foldable](RegistryDoc::space_foldable), or are in
    /// `held` (a scheduled task still launches into them), are left alone.
    /// Destructive on a stale view (a peer's chats or outline rows may not
    /// have arrived yet): callers gate on [`Self::registry_synced`].
    /// Returns how many Spaces were folded.
    pub fn fold_worktree_spaces(&self, held: &std::collections::HashSet<String>) -> usize {
        let device_id = &self.inner.config.device_id;
        let spaces = match self.read(|doc| doc.read_spaces()) {
            Ok(spaces) => spaces,
            Err(err) => {
                tracing::warn!(error = %err, "worktree space fold: space read failed");
                return 0;
            }
        };
        let mut folded = 0;
        for space in spaces
            .iter()
            .filter(|s| s.device_id == *device_id && !held.contains(&s.id))
        {
            if worktree_home_origin(std::path::Path::new(&space.path)).is_none()
                || !self
                    .read(|doc| doc.space_foldable(&space.id))
                    .unwrap_or(false)
            {
                continue;
            }
            let into = match self.space_for_path(&space.path) {
                Ok(into) => into,
                Err(err) => {
                    tracing::warn!(space = %space.id, error = %err, "worktree space fold: no home space");
                    continue;
                }
            };
            match self.mutate(|doc| doc.fold_space(&space.id, &into)) {
                Ok(Some(moved)) => {
                    tracing::info!(
                        space = %space.id, path = %space.path, into = %into, chats = moved.len(),
                        "folded worktree space into its checkout's space"
                    );
                    folded += 1;
                }
                Ok(None) => {}
                Err(err) => {
                    tracing::warn!(space = %space.id, error = %err, "worktree space fold failed");
                }
            }
        }
        folded
    }

    // ── watches (WatchChats / WatchDevices / merged WatchSessions) ──────────

    pub fn watch_chats(&self) -> watch::Receiver<Vec<Chat>> {
        self.inner.chats_tx.subscribe()
    }

    pub fn watch_devices(&self) -> watch::Receiver<Vec<Device>> {
        self.inner.devices_tx.subscribe()
    }

    /// Raw workspace session-status rows (all devices').
    pub fn watch_session_rows(&self) -> watch::Receiver<Vec<Session>> {
        self.inner.sessions_tx.subscribe()
    }

    pub fn watch_spaces(&self) -> watch::Receiver<Vec<Space>> {
        self.inner.spaces_tx.subscribe()
    }

    pub fn watch_sidebar_preferences(&self) -> watch::Receiver<SidebarPreferencesState> {
        self.inner.sidebar_preferences_tx.subscribe()
    }

    /// Mutation acknowledgements and watches share the same ordered revision.
    pub fn sidebar_preferences_snapshot(&self) -> SidebarPreferencesState {
        let synced = self.sync_status().is_some_and(|status| status.synced);
        let doc = lock(&self.inner.reg);
        self.inner.publish_sidebar_preferences(&doc, synced);
        self.inner.sidebar_preferences_tx.borrow().clone()
    }

    /// WatchSessions source: remote devices' rows from the registry merged with
    /// this engine's live status watch (the local view is fresher for our own runs).
    pub fn merged_sessions_watch(
        &self,
        local: watch::Receiver<Vec<Session>>,
    ) -> watch::Receiver<Vec<Session>> {
        let mut rows = self.watch_session_rows();
        let mut local = local;
        let device_id = self.inner.config.device_id.clone();
        let mut index = MergedSessionIndex::default();
        index.update(&device_id, &rows.borrow(), &local.borrow());
        let (tx, rx) = watch::channel(index.snapshot());
        tokio::spawn(async move {
            loop {
                tokio::select! {
                    changed = rows.changed() => if changed.is_err() { break },
                    changed = local.changed() => if changed.is_err() { break },
                    _ = tx.closed() => break,
                }
                if index.update(&device_id, &rows.borrow_and_update(), &local.borrow_and_update()) {
                    #[cfg(test)]
                    crate::sessions::publication_metrics::EMISSIONS.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                    if tx.send(index.snapshot()).is_err() {
                        break;
                    }
                }
            }
        });
        rx
    }

    // ── chat ownership ──────────────────────────────────────────────────────

    /// Writer discipline: the chat's host is its row's `deviceId`. Unknown chats
    /// are claimable — the first run command claims them via [`Self::claim_chat`].
    pub fn is_host(&self, chat_id: &str) -> bool {
        match self.read(|doc| doc.chat(chat_id)) {
            Ok(Some(chat)) => chat.device_id == self.inner.config.device_id,
            Ok(None) => true,
            Err(err) => {
                tracing::warn!(chat = %chat_id, error = %err, "registry chat read failed");
                true
            }
        }
    }

    /// Claim-on-first-command: create the chat row under OUR device id when a run
    /// command arrives for a chat with no row yet. No-op when the row exists.
    ///
    /// The claim is a PARTIAL row write (identity/cwd/space only): the command
    /// plane is nudged and outruns the registry channel, so the client's
    /// `createChat` for the same chat routinely arrives AFTER the claim with
    /// older clocks — fields the claim never wrote (`config`, `title`) must
    /// still land then.
    ///
    /// Resolve project cwd claims to a space. The portable home marker `~`
    /// is the composer's projectless target; preserve it without minting a
    /// project when the run outruns createChat on the registry channel.
    ///
    /// A Chat with a captured execution binding is never claimed: its row is
    /// written by the launch workflow before any command, so a bound Chat
    /// without a live row was deleted, and claiming would revive it under a
    /// possibly freshly minted Space (fallback F7).
    pub fn claim_chat(&self, chat_id: &str, cwd: Option<&str>) -> Result<(), EngineError> {
        if self.read(|doc| doc.chat(chat_id))?.is_some() {
            return Ok(());
        }
        if self.checked_chat_execution_binding(chat_id)?.is_some() {
            return Err(EngineError::Other(format!(
                "Chat {chat_id} has an execution binding but no live chat row; it will not be \
                 recreated"
            )));
        }
        let space_id = match cwd {
            Some("~" | "~/") => None,
            Some(cwd) => Some(self.space_for_path(cwd)?),
            None => None,
        };
        self.mutate(|doc| doc.claim_chat(chat_id, cwd, space_id.as_deref(), Utc::now()));
        Ok(())
    }

    /// The own-device Space [`space_home`] picks, created when none fits.
    fn space_for_path(&self, path: &str) -> Result<String, EngineError> {
        let device_id = &self.inner.config.device_id;
        let spaces = self.read(|doc| doc.read_spaces())?;
        let path = match space_home(&spaces, device_id, path) {
            SpaceHome::Existing(id) => return Ok(id),
            SpaceHome::New(path) => path,
        };
        let space = Space {
            id: crate::new_id(),
            device_id: device_id.clone(),
            path,
            name: None,
            git_detected: false,
            git_checked_at: None,
            checkout_id: None,
            created_at: Utc::now(),
        };
        self.mutate(|doc| {
            doc.create_space_with_pr_prompts(&space, &mast_proto::PrReviewPrompts::neutral())
        })?;
        Ok(space.id)
    }

    /// The chat's configured harness/model row, when present (RunRequest harness
    /// selection; callers fall back to the engine default).
    pub fn chat_config(&self, chat_id: &str) -> Option<ChatConfig> {
        match self.read(|doc| doc.chat(chat_id)) {
            Ok(chat) => chat.and_then(|c| c.config),
            Err(err) => {
                tracing::warn!(chat = %chat_id, error = %err, "registry chat read failed");
                None
            }
        }
    }

    // ── host-side row writes ────────────────────────────────────────────────

    /// Give a user-created chat durable work ownership. Launches with an
    /// explicit item keep their assignment; children and side chats share
    /// their source's item. The registry lock prevents duplicate defaults
    /// when creation and first-command recovery race.
    pub fn ensure_chat_work_item(&self, chat_id: &str) -> Result<String, EngineError> {
        use mast_proto::{
            AssignChatToWorkItemParams, CreateWorkItemParams, WorkOutlineActor, WorkOutlineActorKind,
        };
        if crate::work_outline::writes_disabled() {
            return Err(EngineError::Other(
                "Work Outline changes are turned off on this device".into(),
            ));
        }
        if let Some(hook) = lock(&self.inner.before_ensure_chat_work_item).clone() {
            hook(chat_id).map_err(EngineError::Other)?;
        }
        let personal_root = self.inner.store.root().join("projectless");
        self.mutate(|doc| -> Result<String, EngineError> {
            let chat = doc
                .chat(chat_id)?
                .ok_or_else(|| EngineError::Other("Chat not found".into()))?;
            // A role's predecessor is archived by its own rotation; a retry of
            // that hand-off only needs the item it already has.
            if chat.archived && !chat.is_standing_role_predecessor() {
                return Err(EngineError::Other(
                    "An archived chat cannot start new work".into(),
                ));
            }
            // A Space Manager works across its Space and is never filed
            // under one item, before, during or after holding the role.
            if doc.chat_is_space_manager(chat_id) || doc.chat_was_space_manager(chat_id) {
                return Err(EngineError::Other(
                    "A Space Manager chat has no work item".into(),
                ));
            }
            let space_id = match chat.space_id.as_deref() {
                Some(id) => id.to_owned(),
                None => {
                    if chat.device_id != self.device_id() {
                        return Err(EngineError::Other(
                            "The chat's host must assign its personal Space".into(),
                        ));
                    }
                    std::fs::create_dir_all(&personal_root)?;
                    let id = Space::personal_id(&chat.device_id);
                    if doc.space(&id)?.is_none() {
                        doc.create_space_with_pr_prompts(
                            &Space {
                                id: id.clone(),
                                device_id: chat.device_id.clone(),
                                path: personal_root.to_string_lossy().into_owned(),
                                name: Some("Personal".into()),
                                git_detected: false,
                                git_checked_at: None,
                                checkout_id: None,
                                created_at: Utc::now(),
                            },
                            &mast_proto::PrReviewPrompts::neutral(),
                        )?;
                    }
                    doc.set_chat_space(chat_id, &id)?;
                    id
                }
            };
            if let Some(item) = doc.chat_assigned_work_item(chat_id, &space_id) {
                return Ok(item);
            }
            if space_id == Space::personal_id(&chat.device_id) && chat.device_id != self.device_id() {
                return Err(EngineError::Other(
                    "The chat's host must initialize its personal work item".into(),
                ));
            }
            let actor = WorkOutlineActor {
                kind: WorkOutlineActorKind::System,
                chat_id: None,
                device_id: self.device_id().to_owned(),
                message_id: None,
            };
            let now = Utc::now().timestamp_millis();
            let inherited = chat
                .parent_chat_id
                .as_deref()
                .or(chat.side_of.as_deref())
                .and_then(|parent| doc.chat_assigned_work_item(parent, &space_id));
            let operation_id = format!(
                "chat-item:{}",
                mast_proto::derive_id(chat_id, "default-item")
            );
            let item = match inherited {
                Some(item) => item,
                None => {
                    let id = mast_proto::derive_id(&operation_id, mast_proto::roles::ITEM);
                    if doc.row_state(mast_doc::KIND_WORK_ITEMS, &id) != mast_doc::RowState::Live {
                        doc.create_work_item(
                            &CreateWorkItemParams {
                                space_id: space_id.clone(),
                                parent_work_item_id: None,
                                placement: Default::default(),
                                title: chat_item_title(chat.title.as_deref()),
                                description: None,
                                status: None,
                                operation_id: operation_id.clone(),
                            },
                            &actor,
                            now,
                        )
                        .map_err(|e| EngineError::Other(e.to_wire_message()))?;
                    }
                    if space_id == Space::personal_id(&chat.device_id)
                        && doc.row_state(
                            mast_doc::registry::work_outline::KIND_EXECUTION_CONFIGURATIONS,
                            &format!("w:{id}"),
                        ) == mast_doc::RowState::Absent
                    {
                        let root = personal_root.join(crate::run_journal::sanitize_id(chat_id));
                        std::fs::create_dir_all(&root)?;
                        doc.configure_execution(
                            &mast_proto::ConfigureExecutionParams {
                                scope: mast_proto::ExecutionScope::WorkItem {
                                    work_item_id: id.clone(),
                                },
                                configuration: Some(mast_proto::ExecutionConfiguration::implicit(
                                    root.to_string_lossy(),
                                )),
                                operation_id: operation_id.clone(),
                            },
                            &actor,
                            now,
                        )
                        .map_err(|e| EngineError::Other(e.to_wire_message()))?;
                    }
                    id
                }
            };
            doc.assign_chat_to_work_item(
                &AssignChatToWorkItemParams {
                    chat_id: chat_id.to_owned(),
                    work_item_id: item.clone(),
                    operation_id,
                },
                &actor,
                now,
            )
            .map_err(|e| EngineError::Other(e.to_wire_message()))?;
            Ok(item)
        })
    }

    pub(crate) fn ensure_chat_work_item_best_effort(&self, chat_id: &str) {
        if crate::work_outline::writes_disabled() {
            return;
        }
        if let Err(error) = self.ensure_chat_work_item(chat_id) {
            tracing::warn!(chat = %chat_id, %error, "automatic work item assignment deferred");
        }
    }

    /// Sidebar freshness on message persist: preview = first 120 chars of the last
    /// message's text. Claims the row first so a pre-workspace chat gains one.
    pub fn note_message(&self, chat_id: &str, text: &str) {
        let preview = mast_proto::message_source::preview(text);
        let preview: String = preview.chars().take(120).collect();
        let result = self.claim_chat(chat_id, None).and_then(|_| {
            self.mutate(|doc| doc.set_chat_last_message(chat_id, &preview, Utc::now()))
                .map_err(EngineError::from)
        });
        if let Err(err) = result {
            tracing::warn!(chat = %chat_id, error = %err, "registry last-message write failed");
        }
    }

    /// Resume continuity: stamp the chat row with the harness-native session id
    /// of its latest run and the cwd it was created under. An empty `session_id`
    /// tombstones the row ("do not resume" after a rejected resume). Best-effort:
    /// a missing chat row (claim happens on first command) just returns.
    pub fn set_chat_harness_session(&self, chat_id: &str, session_id: &str, cwd: &str) {
        match self.mutate(|doc| doc.set_chat_harness_session(chat_id, session_id, cwd)) {
            Ok(_) => {}
            Err(err) => {
                tracing::warn!(chat = %chat_id, error = %err, "registry harness-session write failed");
            }
        }
    }

    /// Record how the chat was launched, once. Later calls leave the first
    /// value in place. Returns whether this call wrote it.
    pub fn set_chat_launch_role_if_absent(&self, chat_id: &str, role: mast_proto::LaunchRole) -> Result<bool, EngineError> {
        // A no-op write would still bump the change counter and wake every
        // list watcher; only a missing row or a recorded role is skipped.
        let row = self.registry_row(mast_doc::KIND_CHATS, chat_id);
        if row.as_ref().is_none_or(|row| row.fields.contains_key("launchRole")) {
            return Ok(false);
        }
        Ok(self.mutate(|doc| doc.set_chat_launch_role_if_absent(chat_id, role.as_str()))?)
    }

    /// The launch role stored on the chat row, if one was recorded. A chat
    /// launched before roles were stored has none.
    pub fn chat_launch_role(&self, chat_id: &str) -> Option<String> {
        self.registry_row(mast_doc::KIND_CHATS, chat_id)
            .and_then(|row| row.fields.get("launchRole").and_then(|v| v.as_str().map(str::to_owned)))
    }

    /// Record, once, that quota failover moved the chat's launch. Later calls
    /// keep the first value. Returns whether this call wrote it.
    pub fn set_chat_launch_failover_if_absent(&self, chat_id: &str, failover: &mast_proto::LaunchFailover) -> Result<bool, EngineError> {
        let value = serde_json::to_value(failover).map_err(|e| EngineError::Other(e.to_string()))?;
        Ok(self.mutate(|doc| doc.set_chat_launch_failover_if_absent(chat_id, value))?)
    }

    /// The failover recorded on the chat row, if its launch was moved.
    pub fn chat_launch_failover(&self, chat_id: &str) -> Option<mast_proto::LaunchFailover> {
        self.registry_row(mast_doc::KIND_CHATS, chat_id)
            .and_then(|row| row.fields.get("launchFailover").cloned())
            .and_then(|value| serde_json::from_value(value).ok())
    }

    /// Stamp the model the harness reported it ran the chat on. Best-effort.
    pub fn set_chat_actual_model(&self, chat_id: &str, model: &str) {
        if let Err(err) = self.mutate(|doc| doc.set_chat_actual_model(chat_id, model)) {
            tracing::warn!(chat = %chat_id, error = %err, "registry actual-model write failed");
        }
    }

    /// The chat row's stored harness session `(session_id, cwd)`, if stamped.
    /// The empty-string tombstone passes through — callers must treat it as
    /// "explicitly no resume" (and must NOT fall back to older sources).
    pub fn chat_harness_session(&self, chat_id: &str) -> Option<(String, Option<String>)> {
        match self.read(|doc| doc.chat(chat_id)) {
            Ok(chat) => {
                let chat = chat?;
                let id = chat.harness_session_id?;
                Some((id, chat.harness_session_cwd))
            }
            Err(err) => {
                tracing::warn!(chat = %chat_id, error = %err, "registry chat read failed");
                None
            }
        }
    }

    /// Session-status row upsert (sessions engine transitions land here too, in
    /// addition to the local watch channel).
    pub fn record_session(&self, session: &Session) {
        if let Err(err) = self.mutate(|doc| doc.upsert_session(session)) {
            tracing::warn!(chat = %session.chat_id, error = %err, "registry session write failed");
        }
    }

    // ── Mutate surface (LWW writes accepted from any device) ────────────────

    /// Create a chat, usually *in a project*: the project fixes the host device
    /// and base cwd (`cwd` override = an isolated-worktree path). With no
    /// `space_id` the chat is project-less: `device_id` picks the host and the
    /// cwd defaults to the portable `~` marker (resolved host-side to a
    /// Mast-owned per-chat scratch directory when the run spawns).
    pub fn create_chat(
        &self,
        chat_id: &str,
        space_id: Option<&str>,
        device_id: Option<&str>,
        config: Option<ChatConfig>,
        cwd: Option<String>,
    ) -> Result<(), EngineError> {
        self.create_chat_with_parent(chat_id, space_id, device_id, config, cwd, None)
    }

    /// [`create_chat`](Self::create_chat) recording the creating chat
    /// (`parentChatId`) — the Mast MCP's orchestration link.
    pub fn create_chat_with_parent(
        &self,
        chat_id: &str,
        space_id: Option<&str>,
        device_id: Option<&str>,
        config: Option<ChatConfig>,
        cwd: Option<String>,
        parent_chat_id: Option<String>,
    ) -> Result<(), EngineError> {
        self.create_chat_with_origin(
            chat_id,
            space_id,
            device_id,
            config,
            cwd,
            parent_chat_id.map(ChatOrigin::Parent),
        )
    }

    /// Publish scheduled provenance with the chat so a background run is
    /// hidden even before its work-item assignment arrives.
    pub(crate) fn create_scheduled_chat(
        &self,
        chat_id: &str,
        space_id: Option<&str>,
        config: ChatConfig,
        cwd: String,
        task: mast_proto::ScheduledChat,
        parent: Option<String>,
    ) -> Result<(), EngineError> {
        self.create_chat_with_origin(
            chat_id,
            space_id,
            Some(self.device_id()),
            Some(config),
            Some(cwd),
            Some(ChatOrigin::Scheduled(task, parent)),
        )
    }

    pub(crate) fn create_archived_external_chat(
        &self,
        chat_id: &str,
        space_id: &str,
        config: ChatConfig,
        cwd: String,
        task: mast_proto::ScheduledChat,
    ) -> Result<(), EngineError> {
        self.create_chat_with_origin(
            chat_id,
            Some(space_id),
            Some(self.device_id()),
            Some(config),
            Some(cwd),
            Some(ChatOrigin::ArchivedExternal(task)),
        )
    }

    fn create_chat_with_origin(
        &self,
        chat_id: &str,
        space_id: Option<&str>,
        device_id: Option<&str>,
        config: Option<ChatConfig>,
        cwd: Option<String>,
        origin: Option<ChatOrigin>,
    ) -> Result<(), EngineError> {
        if self.read(|doc| doc.chat(chat_id))?.is_some() {
            // Older launchers could stop after creating the chat but before
            // recording its provenance. Complete that step on recovery.
            if let Some(ChatOrigin::Scheduled(task, _)) = &origin {
                self.mutate(|doc| {
                    if doc
                        .chat(chat_id)?
                        .is_some_and(|chat| chat.scheduled_task_info.is_none())
                    {
                        doc.set_chat_scheduled_task_info(chat_id, task)?;
                    }
                    Ok::<(), mast_doc::DocError>(())
                })?;
            }
            return Ok(());
        }
        let space = match space_id {
            Some(space_id) => match self.read(|doc| doc.space(space_id))? {
                Some(space) => Some(space),
                None => return Err(EngineError::Other(format!("no such space: {space_id}"))),
            },
            None => None,
        };
        let host_device = match (&space, device_id) {
            (Some(space), _) => space.device_id.clone(),
            (None, Some(device_id)) => device_id.to_string(),
            (None, None) => {
                return Err(EngineError::Other(
                    "createChat needs a spaceId or a deviceId".into(),
                ));
            }
        };
        let archived = matches!(&origin, Some(ChatOrigin::ArchivedExternal(_)));
        let provisional = match &origin {
            Some(ChatOrigin::Provisional(tag) | ChatOrigin::ProvisionalUnder(tag, _)) => Some(tag.clone()),
            _ => None,
        };
        let (parent_chat_id, scheduled_task_info) = match origin {
            Some(ChatOrigin::Parent(parent)) if !parent.trim().is_empty() => (Some(parent), None),
            Some(ChatOrigin::ProvisionalUnder(_, parent)) if !parent.trim().is_empty() => (Some(parent), None),
            Some(ChatOrigin::Scheduled(task, parent)) => (parent, Some(task)),
            Some(ChatOrigin::ArchivedExternal(task)) => (None, Some(task)),
            _ => (None, None),
        };
        self.mutate(|doc| {
            if let Some(scope) = provisional.as_deref().and_then(|tag| {
                let prefix = mast_proto::standing_role_provisional_tag(mast_proto::StandingRoleKind::Manager, "");
                tag.strip_prefix(&prefix).and_then(|rest| rest.split('|').next())
            }) {
                doc.check_project_manager_start(scope)
                    .map_err(|error| mast_doc::DocError::Schema(error.to_wire_message()))?;
            }
            doc.upsert_chat(&Chat {
                id: chat_id.to_string(),
                device_id: host_device.clone(),
                title: None,
                archived,
                cwd: Some(cwd.unwrap_or_else(|| {
                    space
                        .as_ref()
                        .filter(|space| !space.is_personal())
                        .map(|s| s.path.clone())
                        .unwrap_or_else(|| "~".to_string())
                })),
                branch: None,
                checkout_id: None,
                source_context: None,
                config,
                last_message_preview: None,
                last_message_at: None,
                created_at: Utc::now(),
                harness_session_id: None,
                // Born on chat2: a brand-new chat has an empty doc — nothing
                // to seed, no migration race to lose. Only pre-existing chats
                // go through the seed+flip path (the host migration sweep).
                room_gen: Some(2),
                harness_session_cwd: None,
                actual_model: None,
                scheduled_task: scheduled_task_info
                    .as_ref()
                    .map(|task| task.task_name.clone()),
                scheduled_task_info,
                standing_role_successor: provisional.clone(),
                launch_role: None,
                hand_off_from: None,
                space_id: space.as_ref().map(|s| s.id.clone()),
                last_seen_at: None,
                parent_chat_id,
                side_of: None,
                followup_of: None,
                side_absorbed_through: None,
                linked_pr_url: None,
                linked_pr_source: None,
                linked_ticket_id: None,
                linked_ticket_source: None,
            })
        })?;
        Ok(())
    }

    /// Create `chat_id` as a side chat of `main_id`: same host, Space, cwd,
    /// checkout and model, read-only, linked by `sideOf` (never
    /// `parentChatId`).
    /// Idempotent by id.
    pub fn create_side_chat(&self, chat_id: &str, main_id: &str) -> Result<Chat, EngineError> {
        if let Some(existing) = self.read(|doc| doc.chat(chat_id))? {
            return Ok(existing);
        }
        let main = self
            .read(|doc| doc.chat(main_id))?
            .ok_or_else(|| EngineError::Other(format!("no such chat: {main_id}")))?;
        if main.is_side_chat() {
            return Err(EngineError::Other("a side chat can't open its own side chat".into()));
        }
        let side = Chat {
            id: chat_id.to_string(),
            device_id: main.device_id.clone(),
            title: Some(mast_proto::side_chat::SIDE_CHAT_TITLE.into()),
            archived: false,
            cwd: main.cwd.clone(),
            branch: main.branch.clone(),
            checkout_id: main.checkout_id.clone(),
            source_context: None,
            // Read-only with approvals off: nobody answers a side chat's
            // prompts (dispatch re-applies this on every run).
            config: main.config.clone().map(|mut config| {
                // Antigravity has no read-only mode: keep the main sandbox.
                if mast_proto::side_chat::harness_supports_read_only(config.harness) {
                    config.sandbox = mast_proto::SandboxLevel::ReadOnly;
                }
                config.auto_approve = true;
                config
            }),
            last_message_preview: None,
            last_message_at: None,
            created_at: Utc::now(),
            harness_session_id: None,
            harness_session_cwd: None,
            actual_model: None,
            space_id: main.space_id.clone(),
            last_seen_at: None,
            room_gen: Some(2),
            parent_chat_id: None,
            side_of: Some(main.id.clone()),
            followup_of: None,
            side_absorbed_through: None,
            scheduled_task: None,
            scheduled_task_info: None,
            standing_role_successor: None,
            launch_role: None,
            hand_off_from: None,
            linked_pr_url: None,
            linked_pr_source: None,
            linked_ticket_id: None,
            linked_ticket_source: None,
        };
        self.mutate(|doc| doc.upsert_chat(&side))?;
        Ok(side)
    }

    /// Create `chat_id` as a conversation that follows up on the finished
    /// scheduled run `run_id`: same host, Space, cwd, checkout and model, but
    /// no `scheduledTaskInfo` (so its turns are never stamped as the task) and
    /// linked by `followupOf`. Idempotent by id, so a retried send with the
    /// same message id reaches the same chat. Refused for a chat that is not a
    /// scheduled run, so a follow-up never chains from another follow-up, and
    /// for a run that has not finished (its session row is not Idle).
    pub fn create_followup_chat(&self, chat_id: &str, run_id: &str) -> Result<Chat, EngineError> {
        if let Some(existing) = self.read(|doc| doc.chat(chat_id))? {
            // Idempotent only for the same link: a colliding id must not
            // silently send the reply to an unrelated chat.
            return if existing.followup_of.as_deref() == Some(run_id) {
                Ok(existing)
            } else {
                Err(EngineError::Other(format!("chat {chat_id} already exists")))
            };
        }
        let run = self
            .read(|doc| doc.chat(run_id))?
            .ok_or_else(|| EngineError::Other(format!("no such chat: {run_id}")))?;
        let Some(task) = run.scheduled_task_info.as_ref() else {
            return Err(EngineError::Other("only a scheduled run can have follow-up chats".into()));
        };
        if task.followups_in_place {
            return Err(EngineError::Other("this run continues replies in place".into()));
        }
        // Only a finished run has a final result to follow up on. A run that is
        // still working or waiting, has errored, or has no session row on this
        // device yet keeps its replies in place, whatever the sender saw.
        if !self
            .session(run_id)
            .is_some_and(|session| session.status == mast_proto::SessionStatus::Idle)
        {
            return Err(EngineError::Other("this run has not finished".into()));
        }
        let followup = Chat {
            id: chat_id.to_string(),
            device_id: run.device_id.clone(),
            title: Some(format!("Follow-up: {}", task.task_name)),
            archived: false,
            cwd: run.cwd.clone(),
            branch: run.branch.clone(),
            checkout_id: run.checkout_id.clone(),
            source_context: None,
            config: run.config.clone(),
            last_message_preview: None,
            last_message_at: None,
            created_at: Utc::now(),
            harness_session_id: None,
            harness_session_cwd: None,
            actual_model: None,
            space_id: run.space_id.clone(),
            last_seen_at: None,
            room_gen: Some(2),
            parent_chat_id: None,
            side_of: None,
            followup_of: Some(run.id.clone()),
            side_absorbed_through: None,
            scheduled_task: None,
            scheduled_task_info: None,
            standing_role_successor: None,
            launch_role: None,
            hand_off_from: None,
            linked_pr_url: None,
            linked_pr_source: None,
            linked_ticket_id: None,
            linked_ticket_source: None,
        };
        self.mutate(|doc| doc.upsert_chat(&followup))?;
        Ok(followup)
    }

    /// Choose whether replies to a finished scheduled run continue in its own
    /// chat. `Ok(false)` when the chat is not a scheduled run.
    pub fn set_scheduled_followups_in_place(&self, chat_id: &str, in_place: bool) -> Result<bool, EngineError> {
        let Some(mut task) = self.read(|doc| doc.chat(chat_id))?.and_then(|chat| chat.scheduled_task_info) else {
            return Ok(false);
        };
        if task.followups_in_place != in_place {
            task.followups_in_place = in_place;
            self.set_chat_scheduled_task_info(chat_id, &task)?;
        }
        Ok(true)
    }

    /// Record how far a side chat has been absorbed into its main chat.
    pub fn set_chat_side_absorbed_through(&self, chat_id: &str, message_id: Option<&str>) -> Result<(), EngineError> {
        self.mutate(|doc| doc.set_chat_side_absorbed_through(chat_id, message_id))?;
        Ok(())
    }

    // ── spaces (Mutate surface + owner stamps) ──────────────────────────────

    /// Create a space (any device). Idempotent by id; a live duplicate of the
    /// same `(deviceId, path)` is a no-op backstop (the UI reuses via
    /// WatchSpaces). `git_detected` is seeded from the picker's FolderEntry;
    /// the owning device's SpacesSync re-verifies.
    pub fn create_space(
        &self,
        space_id: &str,
        device_id: &str,
        path: &str,
        name: Option<String>,
        git_detected: bool,
    ) -> Result<(), EngineError> {
        let spaces = self.read(|doc| doc.read_spaces())?;
        if spaces
            .iter()
            .any(|s| s.id == space_id || (s.device_id == device_id && s.path == path))
        {
            return Ok(());
        }
        self.mutate(|doc| -> Result<(), EngineError> {
            doc.create_space_with_pr_prompts(
                &Space {
                    id: space_id.to_string(),
                    device_id: device_id.to_string(),
                    path: path.to_string(),
                    name,
                    git_detected,
                    git_checked_at: None,
                    checkout_id: None,
                    created_at: Utc::now(),
                },
                &mast_proto::PrReviewPrompts::neutral(),
            )?;
            Ok(())
        })?;
        Ok(())
    }

    pub fn rename_space(&self, space_id: &str, name: Option<&str>) -> Result<bool, EngineError> {
        Ok(self.mutate(|doc| doc.rename_space(space_id, name))?)
    }

    /// Hard-delete a space and its chats (registry cascade — one atomic batch).
    /// The caller (rpc layer) tears down live runs / doc-host handles for the
    /// returned chat ids.
    pub fn delete_space(&self, space_id: &str) -> Result<DeletedSpace, EngineError> {
        Ok(self.mutate(|doc| doc.delete_space(space_id))?)
    }

    /// Synced seen marker (any device; LWW + monotonic guard in the doc layer).
    pub fn mark_chat_seen(
        &self,
        chat_id: &str,
        at: chrono::DateTime<Utc>,
    ) -> Result<bool, EngineError> {
        Ok(self.mutate(|doc| doc.set_chat_seen(chat_id, at))?)
    }

    /// Owner-only git stamp (SpacesSync). Refuses rows owned by another device.
    pub fn set_space_git(
        &self,
        space_id: &str,
        detected: bool,
        checkout_id: Option<&str>,
    ) -> Result<bool, EngineError> {
        match self.read(|doc| doc.space(space_id))? {
            Some(space) if space.device_id == self.inner.config.device_id => {
                Ok(self
                    .mutate(|doc| doc.set_space_git(space_id, detected, checkout_id, Utc::now()))?)
            }
            Some(space) => {
                tracing::warn!(
                    space = %space_id, owner = %space.device_id,
                    "refusing git stamp on space owned by another device"
                );
                Ok(false)
            }
            None => Ok(false),
        }
    }

    #[track_caller]
    pub fn read_spaces(&self) -> Result<Vec<Space>, EngineError> {
        Ok(self.read(|doc| doc.read_spaces())?)
    }

    pub fn rename_chat(&self, chat_id: &str, title: &str) -> Result<bool, EngineError> {
        self.mutate(|doc| {
            if !crate::work_outline::writes_disabled()
                && let Some(chat) = doc.chat(chat_id)?
                && let Some(space) = chat.space_id.as_deref()
            {
                let operation = format!(
                    "chat-item:{}",
                    mast_proto::derive_id(chat_id, "default-item")
                );
                let item_id = mast_proto::derive_id(&operation, mast_proto::roles::ITEM);
                if doc.chat_assigned_work_item(chat_id, space).as_deref() == Some(&item_id)
                    && let Some(item) = doc.row(mast_doc::KIND_WORK_ITEMS, &item_id)
                    && item.fields.get("title").and_then(serde_json::Value::as_str)
                        == Some(chat_item_title(chat.title.as_deref()).as_str())
                {
                    let actor = mast_proto::WorkOutlineActor {
                        device_id: self.device_id().to_owned(),
                        ..Default::default()
                    };
                    doc.update_work_item(
                        &mast_proto::UpdateWorkItemParams {
                            work_item_id: item_id,
                            operation_id: operation,
                            changes: mast_proto::WorkItemChanges {
                                title: Some(chat_item_title(Some(title))),
                                ..Default::default()
                            },
                        },
                        &actor,
                        Utc::now().timestamp_millis(),
                    )
                    .map_err(|e| EngineError::Other(e.to_wire_message()))?;
                }
            }
            Ok(doc.rename_chat(chat_id, title)?)
        })
    }

    pub fn set_chat_scheduled_task(&self, chat_id: &str, task: &str) -> Result<bool, EngineError> {
        Ok(self.mutate(|doc| doc.set_chat_scheduled_task(chat_id, task))?)
    }

    /// Backdate a chat's activity timestamps (epoch ms). Returns false when
    /// the chat doesn't exist.
    pub fn set_chat_activity(
        &self,
        chat_id: &str,
        last_message_at: Option<i64>,
        created_at: Option<i64>,
    ) -> Result<bool, EngineError> {
        let Some(mut chat) = self.read(|doc| doc.chat(chat_id))? else {
            return Ok(false);
        };
        if let Some(ms) = last_message_at {
            chat.last_message_at = chrono::DateTime::<Utc>::from_timestamp_millis(ms);
        }
        if let Some(ms) = created_at
            && let Some(at) = chrono::DateTime::<Utc>::from_timestamp_millis(ms)
        {
            chat.created_at = at;
        }
        self.mutate(|doc| doc.upsert_chat(&chat))?;
        Ok(true)
    }

    /// Re-home a chat to another device (tooling/seeds; a future device
    /// migration flow will drive this). Returns false when the chat doesn't
    /// exist.
    pub fn set_chat_host(&self, chat_id: &str, device_id: &str) -> Result<bool, EngineError> {
        let Some(mut chat) = self.read(|doc| doc.chat(chat_id))? else {
            return Ok(false);
        };
        chat.device_id = device_id.to_string();
        self.mutate(|doc| doc.upsert_chat(&chat))?;
        Ok(true)
    }

    /// Upsert a chat row copied verbatim from another profile (local→synced
    /// import). Same write path as every live mutation, so the row persists
    /// and pushes like any other; the caller fixes `room_gen` beforehand.
    pub fn import_chat_row(&self, chat: &Chat) -> Result<(), EngineError> {
        Ok(self.mutate(|doc| doc.upsert_chat(chat))?)
    }

    /// Upsert a space row copied verbatim from another profile (local→synced
    /// import).
    pub fn import_space_row(&self, space: &Space) -> Result<(), EngineError> {
        Ok(self.mutate(|doc| doc.upsert_space(space))?)
    }

    /// Flip the chat's sync room generation (docs/chat2-sync.md M2) — the
    /// host calls this in the same breath as seeding the chat2 checkpoint.
    pub fn set_chat_room_gen(&self, chat_id: &str, room_gen: u32) -> Result<bool, EngineError> {
        Ok(self.mutate(|doc| doc.set_chat_room_gen(chat_id, room_gen))?)
    }

    #[allow(clippy::type_complexity)] // inline type kept as is; an alias only adds churn
    pub(crate) fn set_before_chat_unarchive(&self, hook: Arc<dyn Fn(&str) -> Result<(), String> + Send + Sync>) {
        *lock(&self.inner.before_chat_unarchive) = Some(hook);
    }

    #[doc(hidden)]
    #[allow(clippy::type_complexity)] // inline type kept as is; an alias only adds churn
    pub fn set_before_ensure_chat_work_item(
        &self,
        hook: std::sync::Arc<dyn Fn(&str) -> Result<(), String> + Send + Sync>,
    ) {
        *lock(&self.inner.before_ensure_chat_work_item) = Some(hook);
    }

    /// Archive or restore `chat_id`. A change is in the chat list when this
    /// returns: a Lead's slot and lease are judged from that list, so a start
    /// right after an archive must see it.
    pub fn set_chat_archived(&self, chat_id: &str, archived: bool) -> Result<bool, EngineError> {
        let changed = {
            let _transition = lock(&self.inner.chat_archive_transition);
            if !archived && self.chat(chat_id)?.is_some_and(|chat| chat.archived) {
                let hook = lock(&self.inner.before_chat_unarchive).clone();
                if let Some(hook) = hook { hook(chat_id).map_err(EngineError::Other)?; }
            }
            self.mutate(|doc| doc.set_chat_archived(chat_id, archived))?
        };
        if changed { self.inner.publish(); }
        if archived && changed { self.settle_archived(chat_id); }
        Ok(changed)
    }

    /// An archived chat can no longer act on what credit fallback raised about
    /// it: resolve those system requests. Runs after the archive lock is gone.
    fn settle_archived(&self, chat_id: &str) {
        if crate::credit_fallback::has_record(self, chat_id) {
            crate::stale_needs_you::resolve_credit_requests(self, chat_id, "The chat was archived");
        }
    }

    /// Archive a chat unless `keep` finds it in use. Takes the archive
    /// transition lock and then the chat's work ingress, the order every other
    /// archive path uses, so `keep` sees a command admitted up to this point.
    pub(crate) fn archive_chat_unless(
        &self,
        chat_id: &str,
        work_ingress: &Mutex<()>,
        keep: impl FnOnce() -> bool,
    ) -> Result<bool, EngineError> {
        let changed = {
            let _transition = lock(&self.inner.chat_archive_transition);
            let _ingress = lock(work_ingress);
            if keep() {
                return Ok(false);
            }
            self.mutate(|doc| doc.set_chat_archived(chat_id, true))?
        };
        if changed {
            self.inner.publish();
            self.settle_archived(chat_id);
        }
        Ok(changed)
    }

    /// A command imported after final archival makes the worker available
    /// again. Do not change a later manual archive.
    pub(crate) fn restore_final_archived_chat(&self, chat_id: &str) -> Result<(), EngineError> {
        let eligible = |doc: &RegistryDoc| {
            doc.chat_archived_by_final_handback(chat_id)
                && doc.chat(chat_id).ok().flatten().is_some_and(|chat| chat.device_id == self.device_id())
        };
        if !self.read(eligible) {
            return Ok(());
        }
        let _transition = lock(&self.inner.chat_archive_transition);
        if !self.read(eligible) {
            return Ok(());
        }
        let hook = lock(&self.inner.before_chat_unarchive).clone();
        if let Some(hook) = hook {
            hook(chat_id).map_err(EngineError::Other)?;
        }
        self.mutate(|doc| {
            if eligible(doc) {
                doc.set_chat_archived(chat_id, false)?;
            }
            Ok::<(), mast_doc::DocError>(())
        })?;
        Ok(())
    }

    pub(crate) fn scheduled_task_actions(&self, key: &str) -> Vec<mast_proto::UserActionRequestView> {
        self.read(|doc| doc.scheduled_task_actions(key, self.device_id()))
    }

    /// Recheck registry protections together with the archive write. Returns
    /// false when a transient protection should defer the scheduled follow-up.
    pub(crate) fn archive_scheduled_run_if<Ready>(
        &self,
        chat_id: &str,
        expected: impl Fn(&Chat) -> bool,
        load_readiness_check: impl FnOnce() -> Result<Ready, EngineError>,
    ) -> Result<bool, EngineError>
    where
        Ready: FnOnce() -> Result<bool, EngineError>,
    {
        enum Status {
            Done,
            Blocked,
            Candidate,
        }
        let status = |doc: &RegistryDoc| -> Result<Status, EngineError> {
            let Some(chat) = doc.chat(chat_id)? else {
                return Ok(Status::Done);
            };
            if chat.device_id != self.device_id()
                || chat.archived
                || doc.scheduled_success_archived(chat_id)
                || !expected(&chat)
                || doc.sidebar_preferences().is_some_and(|prefs| {
                    prefs.pinned_session_ids.iter().any(|id| id == chat_id)
                })
            {
                return Ok(Status::Done);
            }
            if doc.has_open_action_for_chat(chat_id) {
                return Ok(Status::Blocked);
            }
            Ok(Status::Candidate)
        };
        match self.read(status)? {
            Status::Done => return Ok(true),
            Status::Blocked => return Ok(false),
            Status::Candidate => {}
        }
        // Load potentially cold session state after the cheap registry
        // checks, outside the registry lock. Recheck under lock before write.
        let ready = load_readiness_check()?;
        let _transition = lock(&self.inner.chat_archive_transition);
        self.mutate(|doc| match status(doc)? {
            Status::Done => Ok(true),
            Status::Blocked => Ok(false),
            Status::Candidate => {
                if !ready()? {
                    return Ok(false);
                }
                doc.archive_scheduled_success(chat_id)?;
                Ok(true)
            }
        })
    }

    pub(crate) fn open_user_action_chats(&self) -> std::collections::HashSet<String> {
        self.read(RegistryDoc::open_user_action_chats)
    }

    /// Archive time and restore protection of chats that carry them.
    pub fn chat_retention_stamps(
        &self,
    ) -> std::collections::HashMap<String, mast_doc::registry::retention::ChatRetentionStamps> {
        self.read(RegistryDoc::chat_retention_stamps)
    }

    /// True when the final hand-back archived `chat_id`.
    pub(crate) fn chat_archived_by_final_handback(&self, chat_id: &str) -> bool {
        self.read(|doc| doc.chat_archived_by_final_handback(chat_id))
    }

    /// When `chat_id` was archived by an archive that stamped its own time.
    pub(crate) fn chat_archived_since(&self, chat_id: &str) -> Option<i64> {
        self.read(|doc| doc.chat_archived_since(chat_id))
    }

    /// Chats a standing role holds or has held in its chain.
    pub(crate) fn standing_role_chat_ids(&self) -> std::collections::HashSet<String> {
        self.read(|doc| {
            doc.standing_roles()
                .into_iter()
                .flat_map(|role| role.chain.into_iter().chain(role.current_chat_id))
                .collect()
        })
    }

    /// Start the retention clock of this device's scheduled runs that were
    /// archived before archives were stamped. Waits for a synced registry:
    /// a replica that has not heard from the server this boot may not hold a
    /// stamp another device already wrote.
    pub(crate) fn backfill_archived_at(&self, now_ms: i64) -> Result<usize, EngineError> {
        let device = self.device_id();
        if !self.registry_synced()
            || self.read(|doc| doc.unstamped_archived_runs(device).is_empty())
        {
            return Ok(0);
        }
        Ok(self.mutate(|doc| doc.backfill_archived_at(device, now_ms)))
    }

    /// Every permanent purge record, by chat id.
    pub fn chat_purges(&self) -> Vec<mast_doc::registry::ChatPurge> {
        self.read(RegistryDoc::chat_purges)
    }

    /// Commit the permanent purge of one of this device's archived scheduled
    /// runs. Takes the archive-transition lock, so it orders against a restore
    /// on this device, and the registry rechecks every protection in the same
    /// write, so one arriving from another device wins.
    pub(crate) fn commit_scheduled_run_purge(
        &self,
        chat_id: &str,
        expected_archived_at: i64,
        purge_id: &str,
        now_ms: i64,
    ) -> Result<mast_doc::registry::PurgeOutcome, EngineError> {
        let _transition = lock(&self.inner.chat_archive_transition);
        let device = self.device_id();
        Ok(self.mutate(|doc| {
            doc.commit_scheduled_run_purge(chat_id, device, expected_archived_at, purge_id, now_ms)
        })?)
    }

    fn scheduled_run_cleanup_generation(doc: &RegistryDoc) -> u64 {
        doc.kinds_generation(&[
            mast_doc::registry::KIND_CHATS,
            mast_doc::registry::KIND_SIDEBAR_PINS,
            mast_doc::registry::work_outline::KIND_USER_ACTION_REQUESTS,
        ])
    }

    pub(crate) fn scheduled_run_cleanup_marker(&self) -> u64 {
        self.read(Self::scheduled_run_cleanup_generation)
    }

    /// Commit the confirmed set together, provided its registry inputs have
    /// not changed since selection. In particular, a pin or a Required Action
    /// arriving during selection must win over the archive.
    pub(crate) fn archive_scheduled_runs<'a>(
        &self,
        marker: u64,
        ids: impl Iterator<Item = &'a str>,
    ) -> Result<bool, EngineError> {
        let _transition = lock(&self.inner.chat_archive_transition);
        self.mutate(|doc| {
            if Self::scheduled_run_cleanup_generation(doc) != marker {
                return Ok(false);
            }
            for id in ids {
                doc.set_chat_archived(id, true)?;
            }
            Ok(true)
        })
    }

    /// Stamp stable run provenance and the compatible legacy task name together.
    pub fn set_chat_scheduled_task_info(
        &self,
        chat_id: &str,
        task: &mast_proto::ScheduledChat,
    ) -> Result<bool, EngineError> {
        Ok(self.mutate(|doc| doc.set_chat_scheduled_task_info(chat_id, task))?)
}

    /// Recheck the registry row and outline under the same lock as an
    /// automatic archive, so a newly opened request cannot be missed.
    pub(crate) fn archive_chat_if(
        &self,
        chat_id: &str,
        space_id: &str,
        predicate: impl FnOnce(&mast_proto::Chat, &mast_proto::WorkOutlineSnapshot) -> bool,
    ) -> Result<bool, EngineError> {
        let changed = {
        let _transition = lock(&self.inner.chat_archive_transition);
        let synced = self.registry_synced();
        self.mutate(|doc| {
            let Some(chat) = doc.chat(chat_id)? else { return Ok(false); };
            if chat.space_id.as_deref() != Some(space_id) { return Ok(false); }
            // A standing role remains live across turns even when its current chat is idle.
            // Check inside the registry mutation so adoption cannot race automatic archiving.
            if doc.standing_role_of_chat(chat_id).is_some() { return Ok(false); }
            let snapshot = doc.work_outline_snapshot(space_id, synced);
            if !predicate(&chat, &snapshot) { return Ok(false); }
            doc.set_chat_archived(chat_id, true)
        })?
        };
        if changed { self.settle_archived(chat_id); }
        Ok(changed)
    }

    /// [`Self::set_chat_scheduled_task_info`] for many chats in one registry
    /// write. Returns how many rows existed.
    pub fn set_chats_scheduled_task_info(
        &self,
        updates: &[(String, mast_proto::ScheduledChat)],
    ) -> Result<usize, EngineError> {
        if updates.is_empty() {
            return Ok(0);
        }
        Ok(self.mutate(|doc| {
            let mut written = 0;
            for (chat_id, task) in updates {
                written += usize::from(doc.set_chat_scheduled_task_info(chat_id, task)?);
            }
            Ok::<_, mast_doc::DocError>(written)
        })?)
    }

    /// LWW full-config replace on the chat row (zeron `SetChatConfig` — the
    /// composer's mid-session model/reasoning/options changes). Returns false
    /// when the chat doesn't exist.
    pub fn set_chat_config(&self, chat_id: &str, config: &ChatConfig) -> Result<bool, EngineError> {
        Ok(self.mutate(|doc| doc.set_chat_config(chat_id, config))?)
    }

    /// Flip only the chat's approval mode (zeron `setChatAutoApprove`): a
    /// read-modify-write of the row's CURRENT config, so a concurrent
    /// model/reasoning pick from another surface isn't clobbered by a stale
    /// full-config replace. Returns false when the chat doesn't exist or has
    /// no config yet — a config-less row can't be patched (`harness` is
    /// required); the composer creates one via `setChatConfig` instead.
    pub fn set_chat_auto_approve(
        &self,
        chat_id: &str,
        auto_approve: bool,
        approval_rules: bool,
    ) -> Result<bool, EngineError> {
        Ok(self.mutate(|doc| {
            let Some(mut config) = doc.chat(chat_id)?.and_then(|chat| chat.config) else {
                return Ok::<bool, mast_doc::DocError>(false);
            };
            if config.auto_approve == auto_approve && config.approval_rules == approval_rules {
                return Ok(true);
            }
            config.auto_approve = auto_approve;
            config.approval_rules = approval_rules;
            doc.set_chat_config(chat_id, &config)
        })?)
    }

    /// LWW write of one durable link slot (`linkedPrUrl`/`linkedTicketId` +
    /// its source), gated by write-time precedence — manual > created_in_chat
    /// > mentioned (see [`mast_proto::ChatLinkSource::can_overwrite`]).
    /// > `value: None` clears the slot; clearing is manual-only (a mined writer
    /// > passing `value: None` is refused outright — mining only ever adds a
    /// > link, never removes one). Returns `Ok(false)` when the write was
    /// > skipped: no such chat row, a mined clear attempt, or an existing
    /// > higher-or-equal-ranked source blocked it — none of these are errors,
    /// > matching every other best-effort registry write in this file.
    pub fn set_chat_link(
        &self,
        chat_id: &str,
        kind: ChatLinkKind,
        value: Option<&str>,
        source: mast_proto::ChatLinkSource,
    ) -> Result<bool, EngineError> {
        if value.is_none() && source != mast_proto::ChatLinkSource::Manual {
            return Ok(false);
        }
        if kind == ChatLinkKind::Pr {
            return match value {
                Some(url) => self.add_chat_pr_link(chat_id, url, source),
                None => self.clear_chat_pr_links(chat_id),
            };
        }
        let Some(chat) = self.chat(chat_id)? else {
            return Ok(false);
        };
        let current_source = chat.linked_ticket_source;
        if !source.can_overwrite(current_source) {
            return Ok(false);
        }
        // Clearing (value: None) stores no source either — "absent = fall
        // back to inference" per the schema's own contract.
        let stamped_source = value.map(|_| source);
        Ok(self.mutate(|doc| doc.set_chat_ticket_link(chat_id, value, stamped_source))?)
    }

    /// Add one PR without replacing unrelated links. Source precedence is
    /// enforced per canonical URL, not across the chat's whole collection.
    pub fn add_chat_pr_link(
        &self,
        chat_id: &str,
        url: &str,
        source: ChatLinkSource,
    ) -> Result<bool, EngineError> {
        let url = crate::chat_links::canonicalize_pr_url(url);
        if url.is_empty() {
            return Ok(false);
        }
        Ok(self.mutate(|doc| -> Result<bool, mast_doc::DocError> {
            let Some(chat) = doc.chat(chat_id)? else {
                return Ok(false);
            };
            let links = effective_chat_pr_links(doc, chat_id)?;
            let current_source = links
                .iter()
                .find(|link| link.url == url)
                .map(|link| link.source);
            if !source.can_overwrite(current_source) {
                return Ok(false);
            }

            // Materialize a legacy-only link before changing the primary
            // mirror, otherwise adding a second PR would strand the first in
            // a field that can only hold one value.
            if let (Some(legacy_url), Some(legacy_source)) =
                (chat.linked_pr_url.as_deref(), chat.linked_pr_source)
            {
                let legacy_url = crate::chat_links::canonicalize_pr_url(legacy_url);
                doc.upsert_chat_pr_link(
                    chat_id,
                    &ChatPrLink {
                        url: legacy_url,
                        source: legacy_source,
                    },
                )?;
            }
            doc.upsert_chat_pr_link(chat_id, &ChatPrLink { url, source })?;
            mirror_primary_pr_link(doc, chat_id)?;
            Ok(true)
        })?)
    }

    /// Remove exactly one canonical PR URL. Manual RPC callers use this for
    /// per-row unlink; mined writers never call it.
    pub fn remove_chat_pr_link(&self, chat_id: &str, url: &str) -> Result<bool, EngineError> {
        let url = crate::chat_links::canonicalize_pr_url(url);
        Ok(self.mutate(|doc| -> Result<bool, mast_doc::DocError> {
            let Some(chat) = doc.chat(chat_id)? else {
                return Ok(false);
            };
            let legacy_matches = chat
                .linked_pr_url
                .as_deref()
                .map(crate::chat_links::canonicalize_pr_url)
                .as_deref()
                == Some(url.as_str());
            let removed = doc.remove_chat_pr_link(chat_id, &url);
            if legacy_matches {
                doc.set_chat_pr_link(chat_id, None, None)?;
            }
            if removed || legacy_matches {
                mirror_primary_pr_link(doc, chat_id)?;
            }
            Ok(removed || legacy_matches)
        })?)
    }

    /// Remove all durable PR links and clear the legacy primary mirror.
    pub fn clear_chat_pr_links(&self, chat_id: &str) -> Result<bool, EngineError> {
        Ok(self.mutate(|doc| -> Result<bool, mast_doc::DocError> {
            let Some(chat) = doc.chat(chat_id)? else {
                return Ok(false);
            };
            let removed = doc.clear_chat_pr_links(chat_id);
            let had_legacy = chat.linked_pr_url.is_some();
            doc.set_chat_pr_link(chat_id, None, None)?;
            Ok(removed > 0 || had_legacy)
        })?)
    }

    /// Tombstone: removes the chats (and session-status) row; the per-chat session
    /// doc remains untouched.
    pub fn delete_chat(&self, chat_id: &str) -> Result<bool, EngineError> {
        Ok(self.mutate(|doc| doc.delete_chat(chat_id))?)
    }

    pub fn rename_device(&self, device_id: &str, name: &str) -> Result<bool, EngineError> {
        Ok(self.mutate(|doc| doc.rename_device(device_id, name))?)
    }

    // ── git metadata (diff-sync host writes) ────────────────────────────────

    /// HEAD-watcher reconciliation: the branch checked out at the chat's cwd.
    pub fn set_chat_branch(&self, chat_id: &str, branch: &str) -> Result<bool, EngineError> {
        Ok(self.mutate(|doc| doc.set_chat_branch(chat_id, branch))?)
    }

    pub(crate) fn set_chat_branch_if_absent(&self, chat_id: &str, branch: &str) -> Result<bool, EngineError> {
        Ok(self.mutate(|doc| {
            if doc.chat(chat_id)?.is_none_or(|chat| chat.branch.is_some()) { return Ok(false); }
            doc.set_chat_branch(chat_id, branch)
        })?)
    }

    pub(crate) fn set_chat_branch_if_cwd_matches(&self, chat_id: &str, cwd: &str, branch: &str) -> Result<bool, EngineError> {
        Ok(self.mutate(|doc| {
            if doc.chat(chat_id)?.is_none_or(|chat| chat.branch.as_deref().is_some_and(|value| !value.is_empty()) || chat.cwd.as_deref() != Some(cwd)) { return Ok(false); }
            doc.set_chat_branch(chat_id, branch)
        })?)
    }

    pub fn set_chat_source_context(
        &self,
        chat_id: &str,
        context: &mast_proto::ConversationSourceContext,
    ) -> Result<bool, EngineError> {
        Ok(self.mutate(|doc| doc.set_chat_source_context(chat_id, context))?)
    }

    /// Retarget a chat onto another folder (mid-session switch to an existing
    /// worktree). Resume is cwd-scoped — the next run there starts fresh.
    ///
    /// A Chat with a captured execution binding is never retargeted (contract
    /// 6.2): any cwd other than its execution root is refused with
    /// `execution-scope:boundChatRetarget`.
    pub fn set_chat_cwd(&self, chat_id: &str, cwd: &str) -> Result<bool, EngineError> {
        self.guard_bound_retarget(chat_id, cwd)?;
        Ok(self.mutate(|doc| doc.set_chat_cwd(chat_id, cwd))?)
    }

    /// Refuse to move a bound Chat away from its captured execution root.
    pub fn guard_bound_retarget(&self, chat_id: &str, cwd: &str) -> Result<(), EngineError> {
        let Some(binding) = self.checked_chat_execution_binding(chat_id)? else {
            return Ok(());
        };
        let root = binding.resolved.configuration.execution_root;
        let same = !cwd.is_empty()
            && crate::execution_scope::canonical_lenient(std::path::Path::new(&root))
                == crate::execution_scope::canonical_lenient(std::path::Path::new(cwd));
        if same {
            return Ok(());
        }
        Err(EngineError::Other(
            crate::execution_scope::rejection_message(&[
                mast_proto::ExecutionValidationError::BoundChatRetarget {
                    chat_id: chat_id.to_owned(),
                    execution_root: root,
                    requested_path: cwd.to_owned(),
                },
            ]),
        ))
    }

    /// Atomically retarget a chat to a cwd and the identity resolved for that
    /// exact cwd. `None` deliberately clears any prior checkout identity.
    pub fn set_chat_target(
        &self,
        chat_id: &str,
        cwd: &str,
        checkout_id: Option<&str>,
    ) -> Result<bool, EngineError> {
        self.guard_bound_retarget(chat_id, cwd)?;
        Ok(self.mutate(|doc| doc.set_chat_target(chat_id, cwd, checkout_id))?)
    }

    /// Canonical checkout identity for the chat's cwd (diff grouping key).
    pub fn set_chat_checkout(&self, chat_id: &str, checkout_id: &str) -> Result<bool, EngineError> {
        Ok(self.mutate(|doc| doc.set_chat_checkout(chat_id, checkout_id))?)
    }

    pub fn set_chat_checkout_for_cwd(
        &self,
        chat_id: &str,
        expected_cwd: &str,
        checkout_id: &str,
    ) -> Result<bool, EngineError> {
        Ok(self.mutate(|doc| doc.set_chat_checkout_for_cwd(chat_id, expected_cwd, checkout_id))?)
    }

    // ── persistence / teardown ──────────────────────────────────────────────

    /// Persist the snapshot now (shutdown path; bypasses the debounce).
    pub fn flush(&self) {
        self.inner.save_snapshot();
    }

    /// Persist the registry snapshot now and report whether it reached disk,
    /// unlike [`Self::flush`], which logs a failure and moves on. A caller
    /// that must not queue work until the rows it depends on survive a restart
    /// (a standing role's first message) calls this first.
    pub fn persist_registry_now(&self) -> Result<(), EngineError> {
        self.inner.persist_snapshot()
    }

    /// Compare the current assignment and record an immutable handback under
    /// the same registry lock. Do not acknowledge until its snapshot is saved.
    pub(crate) fn prepare_final_handback(
        &self,
        operation_id: &str,
        worker_chat_id: &str,
        expected_space: &str,
        expected_generation: &str,
        report: &str,
        keep_chat: bool,
    ) -> Result<mast_doc::registry::final_handback::FinalHandbackIntent, String> {
        let intent = self.record_final_handback_intent(
            operation_id, worker_chat_id, expected_space, expected_generation, report, keep_chat,
        )?;
        self.persist_registry_now().map_err(|error| error.to_string())?;
        Ok(intent)
    }

    /// The registry half of [`Self::prepare_final_handback`]: record the
    /// intent, or check a replay's local authentication, without saving.
    fn record_final_handback_intent(
        &self,
        operation_id: &str,
        worker_chat_id: &str,
        expected_space: &str,
        expected_generation: &str,
        report: &str,
        keep_chat: bool,
    ) -> Result<mast_doc::registry::final_handback::FinalHandbackIntent, String> {
        self.mutate(|doc| {
            let existing = doc.final_handback_intent(operation_id)?.is_some();
            if !existing && !doc.chat(worker_chat_id)?.is_some_and(|chat| {
                chat.device_id == self.device_id() && !chat.archived
            }) {
                return Err(mast_doc::DocError::Schema("worker chat is unavailable on this device".into()));
            }
            let intent = doc.prepare_final_handback(
                operation_id, worker_chat_id, expected_space, expected_generation, report, keep_chat,
            )?;
            let key = Self::final_handback_ledger_key(&intent);
            let mut pending = lock(&self.inner.pending_ledger_marks);
            if !existing {
                // A replicated intent alone does not establish local authentication.
                pending.push(key);
            } else if !self.ledger_holds(&key) && !pending.contains(&key) {
                return Err(mast_doc::DocError::Schema("final handback has no local authentication receipt".into()));
            }
            Ok(intent)
        }).map_err(|error| error.to_string())
    }

    fn final_handback_ledger_key(intent: &mast_doc::registry::final_handback::FinalHandbackIntent) -> String {
        let tuple = serde_json::to_string(intent).expect("handback intent is serializable");
        format!("final-handback:{}", mast_proto::derive_id(&tuple, "authenticated-intent"))
    }

    pub(crate) fn final_handback_is_locally_authenticated(
        &self,
        intent: &mast_doc::registry::final_handback::FinalHandbackIntent,
    ) -> bool {
        self.ledger_holds(&Self::final_handback_ledger_key(intent))
    }

    pub(crate) fn authenticated_final_handback(
        &self,
        operation_id: &str,
    ) -> Option<mast_doc::registry::final_handback::FinalHandbackIntent> {
        self.read(|doc| doc.final_handback_intent(operation_id))
            .ok()
            .flatten()
            .filter(|intent| self.final_handback_is_locally_authenticated(intent))
    }

    pub(crate) fn locally_authenticated_final_handbacks(&self) -> Vec<mast_doc::registry::final_handback::FinalHandbackIntent> {
        self.read(|doc| doc.final_handback_intents()).into_iter().filter(|intent| {
            self.final_handback_is_locally_authenticated(intent)
                && self.chat(&intent.worker_chat_id).ok().flatten().is_some_and(|chat| chat.device_id == self.device_id())
        }).collect()
    }

    pub(crate) fn has_final_handback_for_assignment(&self, worker: &str, generation: &str) -> bool {
        self.read(|doc| doc.final_handback_intents().iter().any(|intent| {
            intent.worker_chat_id == worker && intent.assignment_generation == generation
                && self.final_handback_is_locally_authenticated(intent)
        }))
    }

    pub(crate) fn has_locally_authenticated_final_handbacks(&self) -> bool {
        self.read(|doc| doc.final_handback_intents().iter().any(|intent| {
            self.final_handback_is_locally_authenticated(intent)
        }))
    }

    pub(crate) fn final_handback_archive_pending(&self, intent: &mast_doc::registry::final_handback::FinalHandbackIntent) -> bool {
        self.read(|doc| !doc.final_handback_archived(intent)
            && doc.chat(&intent.worker_chat_id).ok().flatten().is_some_and(|chat| !chat.archived))
    }

    /// The registry protections and archive marker share the same write
    /// boundary as reassignments, parent changes, pins and Required Actions.
    pub(crate) fn archive_final_handback_if(
        &self,
        intent: &mast_doc::registry::final_handback::FinalHandbackIntent,
        work_ingress: &Mutex<()>,
        ready: impl FnOnce() -> Result<(bool, bool, bool), EngineError>,
    ) -> Result<bool, EngineError> {
        use crate::archivable::{ArchivableInput, AutomaticArchiveEvidence, automatic_archivable};

        let _transition = lock(&self.inner.chat_archive_transition);
        let _ingress = lock(work_ingress);
        // Cheap rejections first, then the (full transcript) readiness read, both
        // before the registry write lock: this runs every couple of seconds per
        // delivered intent. Work ingress is held, so new work cannot slip in
        // between; every registry-side condition is rechecked under the lock.
        let cheap_reject = self.read(|doc| {
            doc.chat(&intent.worker_chat_id).ok().flatten().is_none_or(|chat| chat.archived)
                || doc.final_handback_archived(intent)
                || doc.has_open_action_for_chat(&intent.worker_chat_id)
                || doc.sidebar_preferences().is_some_and(|prefs| {
                    prefs.pinned_session_ids.iter().any(|id| id == &intent.worker_chat_id)
                })
        });
        if cheap_reject {
            return Ok(false);
        }
        let (final_report_delivered, queued, no_owned_subagents) = ready()?;
        self.mutate(|doc| {
            let Some(chat) = doc.chat(&intent.worker_chat_id)? else {
                return Ok(false);
            };
            if chat.archived
                || chat.device_id != self.device_id()
                || chat.space_id.as_deref() != Some(&intent.space_id)
                || chat.parent_chat_id.as_deref() != Some(&intent.parent_chat_id)
                || doc.final_handback_archived(intent)
                || doc.final_handback_intent(&intent.operation_id)?.as_ref() != Some(intent)
                || !self.final_handback_is_locally_authenticated(intent)
            {
                return Ok(false);
            }
            if !doc.chat(&intent.parent_chat_id)?.is_some_and(|parent| {
                parent.device_id == self.device_id()
                    && parent.space_id == chat.space_id
            }) {
                return Ok(false);
            }

            let snapshot = doc.work_outline_snapshot(&intent.space_id, true);
            let assignment = snapshot.assignments.iter().find(|a| a.chat_id == chat.id);
            let item = assignment.and_then(|a| snapshot.item(a.work_item_id.as_deref()?));
            let assignment_relinquished = snapshot.available && assignment.is_some_and(|a| {
                a.state == mast_proto::WorkItemChatAssignmentState::Associated
                    && a.generation.as_deref() == Some(&intent.assignment_generation)
                    && item.and_then(|item| snapshot.project_root(&item.id))
                        .is_some_and(|project| project.id == intent.project_id)
            });
            if !assignment_relinquished || doc.has_open_action_for_chat(&chat.id) {
                return Ok(false);
            }

            let explicitly_kept = intent.keep_chat || doc.sidebar_preferences().is_some_and(|prefs| {
                prefs.pinned_session_ids.iter().any(|id| id == &chat.id)
            });
            let no_owned_chats = !chat.is_background_task_run() && !doc.read_chats()?.iter().any(|child| {
                !child.archived && (child.parent_chat_id.as_deref() == Some(&chat.id)
                    || child.side_of.as_deref() == Some(&chat.id))
            });
            let verdict = automatic_archivable(&ArchivableInput {
                chat: &chat,
                indicator: mast_proto::chat_indicator(&chat, None),
                queued,
                item,
                requests: crate::archivable::requests_of(&snapshot, &chat.id),
                pr_states: Vec::new(),
                now: Utc::now(),
            }, &AutomaticArchiveEvidence {
                assignment_relinquished,
                final_report_delivered,
                owned_work_absent: no_owned_chats && no_owned_subagents,
                explicitly_kept,
            });
            if verdict.archivable {
                doc.archive_final_handback(intent);
            }
            Ok(verdict.archivable)
        })
    }

    /// Persist scheduled follow-up registry writes before acknowledging their
    /// queue entries in the scheduler database.
    pub(crate) fn persist_scheduled_followups(&self) -> Result<(), EngineError> {
        self.inner.persist_snapshot()
    }

    /// Stop the debounce loop and join any blocking save it dispatched.
    #[cfg(feature = "ui-driver-hooks")]
    pub(crate) async fn stop_snapshot_writer(&self) {
        use std::future::{Future, poll_fn};
        use std::pin::Pin;

        let mut writer = self.inner.writer_task.lock().await;
        self.inner.writer_cancel.cancel();
        if let Some(task) = writer.as_mut() {
            let mut hooks = crate::driver_hooks::pins_restart_hooks(self.inner.store.root());
            let result = poll_fn(|cx| {
                let result = Pin::new(&mut *task).poll(cx);
                if result.is_pending()
                    && let Some(hooks) = hooks.take()
                {
                    (hooks.writer_waiting)();
                }
                result
            })
            .await;
            if let Err(error) = result {
                tracing::warn!(%error, "registry snapshot task failed");
            }
            *writer = None;
        }
    }

    #[cfg(feature = "ui-driver-hooks")]
    pub(crate) async fn driver_hold_sidebar_pin_reply(&self) -> Result<(), String> {
        if let Some(hooks) = crate::driver_hooks::pins_restart_hooks(self.inner.store.root()) {
            (hooks.before_reply)().await?;
        }
        Ok(())
    }

    /// Stamp the device's last-seen time and flush on normal quit.
    pub fn shutdown(&self) {
        self.stamp_device_last_seen();
        self.inner.save_snapshot();
    }

    pub(crate) fn stamp_device_last_seen(&self) {
        let now = Utc::now();
        let device_id = self.inner.config.device_id.clone();
        if let Err(err) = self.mutate(|doc| doc.set_device_last_seen(&device_id, now)) {
            tracing::warn!(error = %err, "device lastSeenAt stamp failed");
        }
    }

    #[cfg(feature = "ui-driver-hooks")]
    pub(crate) fn persist_driver_snapshot(&self) -> Result<(), EngineError> {
        self.inner.persist_snapshot()
    }
}

/// The registry side of the delivery seam: revisions and selections come
/// from the local replica; reports land on this host's session-status row.
impl crate::instruction_registry::InstructionRegistry for WorkspaceHost {
    fn instruction_revision(
        &self,
        revision_id: &str,
    ) -> Option<mast_proto::InstructionRevisionView> {
        WorkspaceHost::instruction_revision(self, revision_id)
    }

    fn selected_instruction_revision(
        &self,
        chat_id: &str,
    ) -> Option<mast_proto::InstructionRevisionPin> {
        WorkspaceHost::selected_instruction_revision(self, chat_id)
    }

    fn report_execution_session(&self, chat_id: &str, report: mast_proto::ExecutionSessionReport) {
        WorkspaceHost::report_execution_session(self, chat_id, &report);
    }
}

fn effective_chat_pr_links(
    doc: &RegistryDoc,
    chat_id: &str,
) -> Result<Vec<ChatPrLink>, mast_doc::DocError> {
    let mut by_url: BTreeMap<String, ChatLinkSource> = BTreeMap::new();
    for link in doc.chat_pr_links(chat_id) {
        let url = crate::chat_links::canonicalize_pr_url(&link.url);
        let current = by_url.get(&url).copied();
        if link.source.can_overwrite(current) {
            by_url.insert(url, link.source);
        }
    }
    if let Some(chat) = doc.chat(chat_id)?
        && let (Some(url), Some(source)) = (chat.linked_pr_url, chat.linked_pr_source)
    {
        let url = crate::chat_links::canonicalize_pr_url(&url);
        let current = by_url.get(&url).copied();
        if source.can_overwrite(current) {
            by_url.insert(url, source);
        }
    }
    let mut links: Vec<ChatPrLink> = by_url
        .into_iter()
        .map(|(url, source)| ChatPrLink { url, source })
        .collect();
    links.sort_by(|a, b| {
        pr_link_source_rank(b.source)
            .cmp(&pr_link_source_rank(a.source))
            .then_with(|| a.url.cmp(&b.url))
    });
    Ok(links)
}

fn mirror_primary_pr_link(doc: &mut RegistryDoc, chat_id: &str) -> Result<(), mast_doc::DocError> {
    let primary = effective_chat_pr_links(doc, chat_id)?.into_iter().next();
    doc.set_chat_pr_link(
        chat_id,
        primary.as_ref().map(|link| link.url.as_str()),
        primary.as_ref().map(|link| link.source),
    )?;
    Ok(())
}

fn pr_link_source_rank(source: ChatLinkSource) -> u8 {
    source.rank()
}

impl WorkspaceHostInner {
    fn bump_changed(&self) {
        crate::perf_probe::count("registry.changed_bump", 0);
        self.changed_tx.send_modify(|v| *v = v.wrapping_add(1));
    }

    fn publish(&self) {
        self.publish_lists(false);
    }

    fn publish_lists(&self, clock_tick: bool) {
        let _publishing = lock(&self.publish_lock);
        let registry_synced = lock(&self.room)
            .as_ref()
            .is_some_and(|room| room.stats().synced);
        let _span = crate::perf_probe::span("registry.publish_lists");
        let snapshot = {
            let mut timer = crate::perf_probe::LockTimer::start();
            let mut doc = lock(&self.reg);
            timer.locked();
            // An edge-less host has no room to wait for: its own doc is the
            // authority, so readiness must not depend on a sync that never runs.
            let authoritative = registry_synced
                || self
                    .local_authority
                    .load(std::sync::atomic::Ordering::Relaxed);
            match doc.reconcile_sidebar_pins(authoritative) {
                Ok(true) => {
                    // Persist and transmit cleanup just like a user mutation.
                    self.settle_if_local(&mut doc);
                    self.bump_changed();
                    if let Some(room) = lock(&self.room).as_ref() {
                        room.nudge();
                    }
                }
                Ok(false) => {}
                Err(error) => tracing::warn!(%error, "sidebar pin cleanup failed"),
            }
            self.publish_sidebar_preferences(&doc, registry_synced);
            // Only re-read (and re-parse) the row kinds that changed since
            // the last publish: a session heartbeat must not re-materialize
            // every chat, under the registry lock.
            let mut published = lock(&self.published_generations);
            let settings_kind = mast_doc::registry::work_outline::KIND_WORK_OUTLINE_SPACE_SETTINGS;
            let migration_key = (
                doc.kinds_generation(&[mast_doc::KIND_SPACES]),
                doc.kinds_generation(&[settings_kind]),
            );
            if (registry_synced
                || self
                    .local_authority
                    .load(std::sync::atomic::Ordering::Relaxed))
                && published.pr_prompt_migration != Some(migration_key)
            {
                match migrate_space_pr_prompts(&mut doc, Utc::now().timestamp_millis()) {
                    Ok(changed) => {
                        if changed {
                            self.settle_if_local(&mut doc);
                            self.bump_changed();
                            if let Some(room) = lock(&self.room).as_ref() {
                                room.nudge();
                            }
                        }
                        published.pr_prompt_migration = Some((
                            doc.kinds_generation(&[mast_doc::KIND_SPACES]),
                            doc.kinds_generation(&[settings_kind]),
                        ));
                    }
                    Err(error) => tracing::warn!(%error, "PR prompt migration failed"),
                }
            }
            let chats_gen = doc.kinds_generation(&[mast_doc::KIND_CHATS]);
            let sessions_gen = doc.kinds_generation(&[mast_doc::KIND_SESSIONS]);
            let spaces_gen = doc.kinds_generation(&[mast_doc::KIND_SPACES]);
            (|| -> Result<_, mast_doc::DocError> {
                let devices = doc.read_devices()?;
                let chats = (published.chats != Some(chats_gen))
                    .then(|| {
                        let _span = crate::perf_probe::span("registry.publish.read_chats");
                        doc.read_chats()
                    })
                    .transpose()?;
                let sessions = (published.sessions != Some(sessions_gen))
                    .then(|| {
                        let _span = crate::perf_probe::span("registry.publish.read_sessions");
                        doc.read_sessions()
                    })
                    .transpose()?;
                let spaces = (published.spaces != Some(spaces_gen))
                    .then(|| doc.read_spaces())
                    .transpose()?;
                // Record the generations only once every read succeeded.
                published.chats = Some(chats_gen);
                published.sessions = Some(sessions_gen);
                published.spaces = Some(spaces_gen);
                Ok((devices, chats, sessions, spaces))
            })()
        };
        match snapshot {
            Ok((mut devices, chats, sessions, spaces)) => {
                self.overlay_presence(&mut devices);
                // Retain the latest value even with no subscribers, but don't
                // wake every list for unrelated registry/presence changes.
                if let Some(chats) = chats {
                    publish_if_changed(&self.chats_tx, chats);
                }
                // The periodic presence tick also drives time-based expiry.
                // Unrelated registry writes need no synthetic device event.
                if clock_tick {
                    self.devices_tx.send_replace(devices);
                } else {
                    publish_if_changed(&self.devices_tx, devices);
                }
                if let Some(sessions) = sessions {
                    publish_if_changed(&self.sessions_tx, sessions);
                }
                if let Some(spaces) = spaces {
                    publish_if_changed(&self.spaces_tx, spaces);
                }
            }
            Err(err) => {
                tracing::warn!(error = %err, "registry read failed");
            }
        }
    }

    /// Called under the registry lock so publications cannot overtake one another.
    fn publish_sidebar_preferences(&self, doc: &RegistryDoc, synced: bool) {
        let local_handoffs_owned = self.config.edge.is_none();
        self.sidebar_preferences_tx.send_if_modified(|current| {
            let Some(next) =
                project_sidebar_preferences(doc, local_handoffs_owned, synced, Some(current))
            else {
                return false;
            };
            *current = next;
            true
        });
    }

    /// Fold the 15s presence heartbeats into the device rows' `lastSeenAt`
    /// before publishing. The row is written on boot/shutdown ONLY (server-
    /// state hygiene), so without this overlay every device looks offline
    /// ~70s after its boot — and a genuinely dead host is indistinguishable
    /// from slow sync. Fresh remote heartbeats also fire the peer-alive hook
    /// (dial-cooldown reset).
    fn overlay_presence(&self, devices: &mut [Device]) {
        let mut alive_peers: Vec<String> = Vec::new();
        {
            // No live room handle is NOT "everyone is offline": the cache (fed
            // by past heartbeats and the relay-status probe) still overlays —
            // a dead registry room must never fake an offline badge for
            // devices whose relay connection is fine.
            let room = lock(&self.room);
            let live_map = room
                .as_ref()
                .map(|room| room.presence())
                .unwrap_or_default();
            let mut seen = lock(&self.presence_seen);
            let now = now_ms();
            let mut live_fresh_peers = 0usize;
            for device in devices.iter_mut() {
                // Freshest of the live presence entry and the cache: the room
                // map's 30s TTL (and its empty state right after a rejoin)
                // must not erase freshness this engine already witnessed — the
                // device is offline only once heartbeats genuinely stop
                // arriving for the UI's whole online window.
                let live = live_map.get(&device.id).copied();
                if device.id != self.config.device_id
                    && live.is_some_and(|ms| now.saturating_sub(ms) < PRESENCE_FRESH_MS)
                {
                    live_fresh_peers += 1;
                }
                let cached = seen.get(&device.id).copied();
                let Some(ms) = live.into_iter().chain(cached).max() else {
                    continue;
                };
                seen.insert(device.id.clone(), ms);
                if let Some(at) = chrono::DateTime::<Utc>::from_timestamp_millis(ms)
                    && device.last_seen_at.is_none_or(|prev| prev < at)
                {
                    device.last_seen_at = Some(at);
                }
                if device.id != self.config.device_id && now.saturating_sub(ms) < PRESENCE_FRESH_MS
                {
                    alive_peers.push(device.id.clone());
                }
            }
            if let Some(room) = room.as_ref() {
                self.check_presence_deafness(room, live_fresh_peers, now);
            }
        }
        if alive_peers.is_empty() {
            return;
        }
        let hook = lock(&self.peer_alive).clone();
        if let Some(hook) = hook {
            for id in &alive_peers {
                hook(id);
            }
        }
    }

    /// The deaf-socket tripwire (see [`PresenceWatch`]). LIVE presence
    /// freshness only — never the seen-cache or relay probe. Escalation
    /// ladder: first all-dark observation → deadline-checked probe (free on a
    /// healthy room); still dark [`PRESENCE_DEAF_REDIAL_MS`] later → fresh-
    /// socket redial (the only cure when the server→client path drops even
    /// probe answers). Disarms after the redial and re-arms when a peer is
    /// next seen live, so a genuinely-offline fleet costs one probe + one
    /// redial, ever.
    fn check_presence_deafness(&self, room: &RegistryClient, live_fresh_peers: usize, now: i64) {
        let mut watch = lock(&self.presence_watch);
        if live_fresh_peers > 0 {
            watch.armed = true;
            watch.dark_since_ms = 0;
            watch.probed = false;
            return;
        }
        if !watch.armed {
            return;
        }
        if watch.dark_since_ms == 0 {
            watch.dark_since_ms = now;
        }
        if !watch.probed {
            tracing::info!(
                "all live peer presence went dark; probing registry room (deaf-socket tripwire)"
            );
            room.probe();
            watch.probed = true;
        } else if now.saturating_sub(watch.dark_since_ms) > PRESENCE_DEAF_REDIAL_MS {
            tracing::warn!(
                dark_ms = now.saturating_sub(watch.dark_since_ms),
                "peer presence still dark after probe; requesting registry room redial"
            );
            room.redial();
            watch.armed = false;
            watch.dark_since_ms = 0;
            watch.probed = false;
        }
    }

    /// Fold queued writes into the local table when no server will ever ack
    /// them (call under the registry lock, right after a write).
    fn settle_if_local(&self, doc: &mut RegistryDoc) {
        if self
            .local_authority
            .load(std::sync::atomic::Ordering::SeqCst)
        {
            doc.settle_pending_locally();
        }
    }

    fn save_snapshot(&self) {
        if let Err(error) = self.persist_snapshot() {
            tracing::warn!(%error, "registry snapshot save failed");
        }
    }

    fn persist_snapshot(&self) -> Result<(), EngineError> {
        // Keep export and disk write serialized: an older background snapshot
        // must not overwrite an acknowledged migration's durable snapshot.
        // `saved` does that; `reg` is held only for the encode, so readers
        // and writers don't wait behind the disk write.
        let mut saved_mark = lock(&self.saved);
        let _span = crate::perf_probe::span("registry.persist_snapshot");
        let (bytes, marks, mark) = {
            let mut timer = crate::perf_probe::LockTimer::start();
            let mut doc = lock(&self.reg);
            timer.locked();
            // Any write that bypassed `mutate` settles before it is persisted.
            self.settle_if_local(&mut doc);
            let mark = doc.persist_mark();
            if *saved_mark == Some(mark) && lock(&self.pending_ledger_marks).is_empty() {
                // Nothing persisted changed since the last save (a room
                // rejoin, a mutate whose closure wrote nothing, a second
                // persist-now): the snapshot on disk is already this one.
                self.snapshot_stats.skipped.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                return Ok(());
            }
            let bytes = doc.to_bytes()?;
            // Copied under the registry lock: exactly the marks whose writes
            // are in `bytes` (see `WorkspaceHost::work_outline_mutate`). They
            // stay pending until the write lands, so a replay that checks
            // them while this save is in flight still finds them.
            let marks = lock(&self.pending_ledger_marks).clone();
            (bytes, marks, mark)
        };
        #[cfg(test)]
        if let Some((reached, release)) = lock(&self.snapshot_stats.write_gate).take() {
            let _ = reached.send(());
            let _ = release.recv();
        }
        let saved = if marks.is_empty() {
            self.store.save_snapshot(REGISTRY_DOC_ID, &bytes)
        } else {
            self.store
                .save_snapshot_marking_processed(REGISTRY_DOC_ID, &bytes, &marks)
        };
        match saved {
            Ok(()) => {
                if !marks.is_empty() {
                    // Now in the ledger. Marks pushed during the write stay
                    // pending for the next save.
                    lock(&self.pending_ledger_marks).retain(|key| !marks.contains(key));
                }
                *saved_mark = Some(mark);
                self.snapshot_stats.written.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                Ok(())
            }
            // The marks were never removed, so the next save retries them.
            Err(error) => Err(EngineError::Other(format!("registry snapshot save failed: {error}"))),
        }
    }

    /// Presence heartbeat — a memory-only frame on the room, never a row write.
    fn presence_tick(&self) {
        if let Some(room) = lock(&self.room).as_ref() {
            room.set_presence(now_ms());
        }
    }
}

/// The checkout a linked git worktree was made from: `<path>/.git` is a FILE
/// containing `gitdir: <git-dir>/worktrees/<name>`. A plain repo's git dir is
/// `<root>/.git`; a submodule's is `<super>/.git/modules/<name>`, whose
/// checkout is its `core.worktree` (e.g. `<super>/flagship`). `None` for a
/// primary checkout (submodule primaries included), a non-repo folder, or any
/// other layout (bare-repo worktrees have no working copy to attribute to).
/// Pure fs reads — no git subprocess; this runs on the synchronous claim path.
pub(crate) fn linked_worktree_root(path: &std::path::Path) -> Option<String> {
    let gitfile = path.join(".git");
    if !std::fs::metadata(&gitfile).ok()?.is_file() {
        return None;
    }
    let content = std::fs::read_to_string(&gitfile).ok()?;
    let target = content
        .lines()
        .find_map(|line| line.strip_prefix("gitdir:"))?
        .trim();
    let mut target = std::path::PathBuf::from(target);
    if target.is_relative() {
        // Rare (`worktree.useRelativePaths`); canonicalize resolves the
        // `../..` hops against the real filesystem.
        target = std::fs::canonicalize(path.join(target)).ok()?;
    }
    // Git writes `commondir` into every worktree's admin dir; a submodule
    // whose own path has a `worktrees` segment doesn't have one.
    let worktrees = target.parent()?;
    if worktrees.file_name()? != "worktrees" || !target.join("commondir").is_file() {
        return None;
    }
    let git_dir = worktrees.parent()?;
    let root = if git_dir.file_name()? == ".git" {
        git_dir.parent()?.to_path_buf()
    } else {
        submodule_checkout(git_dir)?
    };
    Some(root.to_string_lossy().into_owned())
}

/// The working tree of a submodule git dir (`<super>/.git/modules/<name>`):
/// its `core.worktree` (git writes it to `config.worktree` once
/// `extensions.worktreeConfig` is on), else the path the `modules/` nesting
/// spells out.
fn submodule_checkout(git_dir: &std::path::Path) -> Option<std::path::PathBuf> {
    for file in ["config.worktree", "config"] {
        if let Ok(config) = std::fs::read_to_string(git_dir.join(file))
            && let Some(worktree) = core_worktree(&config)
        {
            return Some(crate::execution_scope::lexical(&git_dir.join(worktree)));
        }
    }
    let mut names = Vec::new();
    let mut cursor = git_dir;
    loop {
        names.push(cursor.file_name()?);
        let modules = cursor.parent()?;
        if modules.file_name()? != "modules" {
            return None;
        }
        let owner = modules.parent()?;
        if owner.file_name()? == ".git" {
            let mut checkout = owner.parent()?.to_path_buf();
            checkout.extend(names.iter().rev());
            return Some(checkout);
        }
        cursor = owner;
    }
}

/// `core.worktree` from a git config file's text.
fn core_worktree(config: &str) -> Option<&str> {
    let mut in_core = false;
    for line in config.lines().map(str::trim) {
        if let Some(section) = line.strip_prefix('[') {
            in_core = section
                .trim_end_matches(']')
                .trim()
                .eq_ignore_ascii_case("core");
            continue;
        }
        if !in_core {
            continue;
        }
        if let Some((key, value)) = line.split_once('=')
            && key.trim().eq_ignore_ascii_case("worktree")
        {
            return Some(value.trim().trim_matches('"'));
        }
    }
    None
}

/// Where a chat at `path` belongs among this device's Spaces.
#[derive(Debug, PartialEq, Eq)]
pub(crate) enum SpaceHome {
    Existing(String),
    /// No Space fits; create one at this path.
    New(String),
}

/// A linked worktree belongs to the Space it was started from: the closest
/// Space at or above the checkout it was made from that also holds the
/// worktree folder (a flagship worktree under `workspace/.worktrees` belongs
/// to `workspace`, not `workspace/flagship`), short of a broad root like
/// HOME; else the checkout's own Space. Never a Space at the worktree path
/// itself. Any other path, a worktree whose checkout is a broad root
/// included, belongs to the Space at exactly that path.
///
/// Only worktrees compare paths resolved (git writes `gitdir:` with symlinks
/// resolved, Space paths are stored as entered), and only after an exact
/// match fails: resolving touches the filesystem of every Space.
pub(crate) fn space_home(spaces: &[Space], device_id: &str, path: &str) -> SpaceHome {
    use crate::execution_scope::canonical_lenient;
    let own: Vec<&Space> = spaces.iter().filter(|s| s.device_id == device_id).collect();
    let exact = |at: &str| own.iter().find(|s| s.path == at).map(|s| s.id.clone());
    let Some(origin) = worktree_home_origin(std::path::Path::new(path)) else {
        return exact(path).map_or_else(|| SpaceHome::New(path.to_string()), SpaceHome::Existing);
    };
    let resolved = std::cell::OnceCell::new();
    let at = |dir: &std::path::Path| {
        if let Some(id) = dir.to_str().and_then(exact) {
            return Some(id);
        }
        let dir = canonical_lenient(dir);
        resolved
            .get_or_init(|| {
                own.iter()
                    .map(|s| {
                        (
                            s.id.clone(),
                            canonical_lenient(std::path::Path::new(&s.path)),
                        )
                    })
                    .collect::<Vec<_>>()
            })
            .iter()
            .find(|(_, space)| *space == dir)
            .map(|(id, _)| id.clone())
    };
    let checkout = std::path::Path::new(&origin);
    let worktree = canonical_lenient(std::path::Path::new(path));
    checkout
        .ancestors()
        .take_while(|dir| !crate::repos::is_broad_workspace_root_resolved(dir))
        .filter(|dir| worktree.starts_with(canonical_lenient(dir)))
        .find_map(at)
        .or_else(|| at(checkout))
        .map_or(SpaceHome::New(origin), SpaceHome::Existing)
}

/// [`worktree_origin`], unless the worktree came from a broad root like HOME
/// (a deleted `~/.claude/worktrees/<name>`): no Space should collect those.
fn worktree_home_origin(path: &std::path::Path) -> Option<String> {
    worktree_origin(path).filter(|origin| {
        !crate::repos::is_broad_workspace_root_resolved(std::path::Path::new(origin))
    })
}

/// [`linked_worktree_root`], plus a worktree folder that is already gone:
/// anything under `.worktrees` (the agent-mode scripts and chat worktrees) or
/// `.claude/worktrees` (Claude Code) came from the folder holding that. A
/// deleted worktree under Mast's own worktrees root (`~/.mast/worktrees/
/// <repoName>/<name>`) is not recognized: its path names only the repo's
/// folder, not where the repo lives.
fn worktree_origin(path: &std::path::Path) -> Option<String> {
    if let Some(root) = linked_worktree_root(path) {
        return Some(root);
    }
    if path.exists() {
        return None;
    }
    let holder = path.ancestors().find_map(|dir| {
        let name = dir.file_name()?;
        let parent = dir.parent()?;
        if name == ".worktrees" {
            Some(parent)
        } else if name == "worktrees" && parent.file_name()? == ".claude" {
            parent.parent()
        } else {
            None
        }
    })?;
    Some(holder.to_string_lossy().into_owned())
}

/// Index both sources independently so a registry mirror of a local update
/// does not rebuild or publish the same merged snapshot again.
#[derive(Default)]
struct MergedSessionIndex {
    remote: std::collections::BTreeMap<String, Session>,
    local: std::collections::BTreeMap<String, Session>,
    merged: std::collections::BTreeMap<String, Session>,
}

impl MergedSessionIndex {
    fn update(&mut self, device_id: &str, rows: &[Session], local: &[Session]) -> bool {
        #[cfg(test)]
        let publication_start = crate::sessions::publication_metrics::cpu_ns();
        let mut changed = std::collections::HashSet::new();
        fn update_source<'a>(index: &mut std::collections::BTreeMap<String, Session>, rows: impl Iterator<Item = &'a Session>, changed: &mut std::collections::HashSet<String>) {
            let mut present = std::collections::HashSet::new();
            for row in rows {
                present.insert(row.chat_id.as_str());
                if index.get(&row.chat_id) != Some(row) {
                    index.insert(row.chat_id.clone(), row.clone());
                    changed.insert(row.chat_id.clone());
                }
            }
            index.retain(|id, _| {
                if present.contains(id.as_str()) { true } else {
                    changed.insert(id.clone());
                    false
                }
            });
        }
        update_source(&mut self.remote, rows.iter().filter(|row| row.device_id != device_id), &mut changed);
        update_source(&mut self.local, local.iter(), &mut changed);
        let mut output_changed = false;
        for id in changed {
            let next = self.local.get(&id).or_else(|| self.remote.get(&id));
            if self.merged.get(&id) != next {
                output_changed = true;
                match next {
                    Some(row) => { self.merged.insert(id, row.clone()); }
                    None => { self.merged.remove(&id); }
                }
            }
        }
        #[cfg(test)]
        crate::sessions::publication_metrics::record(&crate::sessions::publication_metrics::MERGES, &crate::sessions::publication_metrics::MERGE_CPU, publication_start);
        output_changed
    }

    fn snapshot(&self) -> Vec<Session> {
        #[cfg(test)]
        let start = crate::sessions::publication_metrics::cpu_ns();
        let snapshot = self.merged.values().cloned().collect();
        #[cfg(test)]
        crate::sessions::publication_metrics::MERGE_CPU.fetch_add(crate::sessions::publication_metrics::cpu_ns() - start, std::sync::atomic::Ordering::Relaxed);
        snapshot
    }
}

/// Background task: relay-verified presence. Every [`RELAY_PROBE_INTERVAL_MS`],
/// for each known device whose merged heartbeat freshness has gone stale, ask
/// its DeviceRoom whether the host socket is live (`/device/{id}/status`); a
/// positive answer refreshes the presence cache so the overlay keeps the badge
/// online. The DeviceRoom shares no machinery with the registry room, so a
/// false "offline" now requires BOTH independent paths to be down — at which
/// point the device is, for every purpose the app has, genuinely offline.
/// Steady state (healthy room, fresh heartbeats) probes nothing.
async fn relay_probe_task(weak: Weak<WorkspaceHostInner>) {
    let mut tick = tokio::time::interval(std::time::Duration::from_millis(RELAY_PROBE_INTERVAL_MS));
    tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    tick.tick().await; // consume the immediate first tick
    let client = reqwest::Client::new();
    loop {
        tick.tick().await;
        let Some(inner) = weak.upgrade() else { return };
        let Some(edge) = inner.config.edge.clone() else {
            return;
        };
        let self_id = inner.config.device_id.clone();
        let now = now_ms();
        let stale: Vec<String> = {
            let Ok(devices) = lock(&inner.reg).read_devices() else {
                continue;
            };
            let seen = lock(&inner.presence_seen);
            devices
                .into_iter()
                .filter(|d| d.id != self_id)
                .filter(|d| {
                    seen.get(&d.id)
                        .is_none_or(|ms| now.saturating_sub(*ms) >= PRESENCE_FRESH_MS)
                })
                .map(|d| d.id)
                .collect()
        };
        drop(inner);
        if stale.is_empty() {
            continue;
        }
        let Ok(bearer) = edge.bearer().await else {
            continue; // no usable token yet
        };
        let mut refreshed = false;
        for device_id in stale {
            let url = format!(
                "{}/device/{}/status",
                edge.url.trim_end_matches('/'),
                device_id
            );
            let response = client
                .get(&url)
                .bearer_auth(&bearer)
                .timeout(RELAY_PROBE_TIMEOUT)
                .send()
                .await;
            let Ok(response) = response else { continue };
            if !response.status().is_success() {
                continue;
            }
            let Ok(body) = response.json::<serde_json::Value>().await else {
                continue;
            };
            if body
                .get("hostConnected")
                .and_then(serde_json::Value::as_bool)
                == Some(true)
            {
                let Some(inner) = weak.upgrade() else { return };
                lock(&inner.presence_seen).insert(device_id.clone(), now_ms());
                tracing::debug!(device = %device_id, "presence: relay-verified alive");
                refreshed = true;
            }
        }
        if refreshed && let Some(inner) = weak.upgrade() {
            inner.publish();
        }
    }
}

/// Background task: reacts to registry changes (local mutations and applied
/// server frames) by re-publishing the watch channels and debouncing snapshots,
/// and refreshes presence every [`PRESENCE_INTERVAL_MS`]. Holds only a weak
/// handle so a dropped host tears the task down.
async fn workspace_task(
    weak: Weak<WorkspaceHostInner>,
    mut changed_rx: watch::Receiver<u64>,
    cancel: tokio_util::sync::CancellationToken,
) {
    let mut presence =
        tokio::time::interval(std::time::Duration::from_millis(PRESENCE_INTERVAL_MS));
    presence.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    presence.tick().await; // consume the immediate first tick
    let mut schedule = SaveCoalescer::default();
    while !cancel.is_cancelled() {
        #[cfg(not(feature = "ui-driver-hooks"))]
        let timing = SNAPSHOT_SAVE_TIMING;
        // The ui-driver's pin-restart scenario holds the background save
        // and waits for it, so it keeps the old prompt schedule.
        #[cfg(feature = "ui-driver-hooks")]
        let timing = match weak.upgrade() {
            Some(inner) if crate::driver_hooks::pins_restart_hooks(inner.store.root()).is_some() => {
                DRIVER_SAVE_TIMING
            }
            _ => SNAPSHOT_SAVE_TIMING,
        };
        let save_due = schedule.due(timing);
        let sleep_until = save_due.unwrap_or_else(tokio::time::Instant::now);
        tokio::select! {
            _ = cancel.cancelled() => break,
            changed = changed_rx.changed() => {
                if changed.is_err() {
                    break; // host (and its change sender) is gone
                }
                let Some(inner) = weak.upgrade() else { break };
                inner.publish();
                schedule.changed(tokio::time::Instant::now());
            }
            _ = tokio::time::sleep_until(sleep_until), if save_due.is_some() => {
                schedule.saving();
                let Some(inner) = weak.upgrade() else { break };
                if let Err(error) = tokio::task::spawn_blocking(move || {
                    #[cfg(feature = "ui-driver-hooks")]
                    let hooks = crate::driver_hooks::pins_restart_hooks(inner.store.root());
                    #[cfg(feature = "ui-driver-hooks")]
                    if let Some(hooks) = &hooks {
                        let pins = lock(&inner.reg).sidebar_preferences()
                            .map(|prefs| prefs.scheduled_pinned_task_ids)
                            .unwrap_or_default();
                        (hooks.before_debounced_save)(&pins);
                    }
                    inner.save_snapshot();
                    #[cfg(feature = "ui-driver-hooks")]
                    if let Some(hooks) = hooks {
                        (hooks.after_debounced_save)();
                    }
                }).await {
                    tracing::warn!(%error, "registry snapshot worker failed");
                }
                schedule.saved(tokio::time::Instant::now());
            }
            _ = presence.tick() => {
                let Some(inner) = weak.upgrade() else { break };
                inner.presence_tick();
                // Re-publish on the same cadence: remote heartbeats decay when a
                // device goes silent, and watchers (the UI online dot, "host
                // offline" hints) need a tick to observe that staleness.
                inner.publish_lists(true);
            }
        }
    }
}

/// Materialize legacy defaults only for Spaces that do not already have prompts.
fn migrate_space_pr_prompts(doc: &mut RegistryDoc, now_ms: i64) -> Result<bool, EngineError> {
    let generation = doc.generation();
    for space in doc.read_spaces()? {
        if let Err(error) = doc.initialize_pr_review_prompts(
            &space.id,
            &mast_proto::PrReviewPrompts::legacy(),
            now_ms,
        ) {
            tracing::warn!(space_id = %space.id, ?error, "PR prompt migration failed");
        }
    }
    Ok(doc.generation() != generation)
}

fn publish_if_changed<T: PartialEq>(sender: &watch::Sender<T>, value: T) {
    sender.send_if_modified(|current| {
        if *current == value {
            false
        } else {
            *current = value;
            true
        }
    });
}

fn device_name_on_boot(existing_name: Option<&str>, detected_name: &str) -> String {
    existing_name
        .filter(|name| {
            let name = name.trim();
            !name.is_empty() && name != crate::LEGACY_UNKNOWN_DEVICE_NAME
        })
        .unwrap_or(detected_name)
        .to_string()
}

/// Plain-HTTPS registry pull/push derived from the SAME WebSocket URL
/// provider the dial uses (`wss://…/registry/{org}/ws?token=…&device=…`):
/// swap the scheme, swap the `/ws` leaf for `/rows` or `/push`, keep the
/// fresh token+device the provider already mints per attempt. No second
/// auth path to maintain, and the `?beat=1` keeps presence alive for a
/// device that can only reach the edge over HTTPS.
struct WsDerivedRegistryTransport {
    url: Arc<dyn mast_sync::UrlProvider>,
    client: reqwest::Client,
}

impl WsDerivedRegistryTransport {
    fn new(url: Arc<dyn mast_sync::UrlProvider>) -> Self {
        Self {
            url,
            client: reqwest::Client::new(),
        }
    }

    async fn leaf_url(
        provider: &Arc<dyn mast_sync::UrlProvider>,
        leaf: &str,
    ) -> Result<(reqwest::Url, Option<String>), mast_sync::SyncError> {
        let ws = provider.url().await?;
        let mut u = reqwest::Url::parse(&ws)
            .map_err(|e| mast_sync::SyncError::Protocol(format!("bad ws url: {e}")))?;
        let scheme = if u.scheme() == "wss" { "https" } else { "http" };
        let _ = u.set_scheme(scheme);
        let path = u.path().to_string();
        let Some(base) = path.strip_suffix("/ws") else {
            return Err(mast_sync::SyncError::Protocol(
                "ws url without /ws leaf".into(),
            ));
        };
        let new_path = format!("{base}/{leaf}");
        u.set_path(&new_path);
        // Move the WS URL's ?token= into a bearer header (HTTP supports
        // headers; query strings can reach request logs). Other params
        // (device) stay.
        let token = u
            .query_pairs()
            .find(|(k, _)| k == "token")
            .map(|(_, v)| v.into_owned());
        let kept: Vec<(String, String)> = u
            .query_pairs()
            .filter(|(k, _)| k != "token")
            .map(|(k, v)| (k.into_owned(), v.into_owned()))
            .collect();
        u.query_pairs_mut().clear();
        for (k, v) in kept {
            u.query_pairs_mut().append_pair(&k, &v);
        }
        Ok((u, token))
    }
}

impl mast_sync::RegistryTransport for WsDerivedRegistryTransport {
    fn fetch(
        &self,
        since: u64,
    ) -> futures::future::BoxFuture<'static, Result<String, mast_sync::SyncError>> {
        let provider = self.url.clone();
        let client = self.client.clone();
        Box::pin(async move {
            let (mut u, token) = Self::leaf_url(&provider, "rows").await?;
            u.query_pairs_mut()
                .append_pair("since", &since.to_string())
                .append_pair("beat", "1");
            let mut req = client.get(u);
            if let Some(token) = token {
                req = req.bearer_auth(token);
            }
            let resp = req
                .send()
                .await
                .map_err(|e| mast_sync::SyncError::WebSocket(describe_http_error(e)))?;
            if !resp.status().is_success() {
                return Err(mast_sync::SyncError::Protocol(format!(
                    "registry pull http {}",
                    resp.status()
                )));
            }
            resp.text()
                .await
                .map_err(|e| mast_sync::SyncError::WebSocket(describe_http_error(e)))
        })
    }

    fn push(
        &self,
        body: String,
    ) -> futures::future::BoxFuture<'static, Result<String, mast_sync::SyncError>> {
        let provider = self.url.clone();
        let client = self.client.clone();
        Box::pin(async move {
            let (u, token) = Self::leaf_url(&provider, "push").await?;
            let mut req = client
                .post(u)
                .header("content-type", "application/json")
                .body(body);
            if let Some(token) = token {
                req = req.bearer_auth(token);
            }
            let resp = req
                .send()
                .await
                .map_err(|e| mast_sync::SyncError::WebSocket(describe_http_error(e)))?;
            if !resp.status().is_success() {
                return Err(mast_sync::SyncError::Protocol(format!(
                    "registry push http {}",
                    resp.status()
                )));
            }
            resp.text()
                .await
                .map_err(|e| mast_sync::SyncError::WebSocket(describe_http_error(e)))
        })
    }
}

/// How a chat stands to a project's Manager role.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ManagerClaim {
    /// The chat holds the role.
    Holds,
    /// The chat is about to hold it: a first start or a reserved successor.
    Pending,
    /// Neither: the chat will not hold the role.
    None,
}

#[cfg(test)]
#[path = "workspace_host/snapshot_save_tests.rs"]
mod snapshot_save_tests;

#[cfg(test)]
#[path = "workspace_host/snapshot_bench.rs"]
mod snapshot_bench;

#[cfg(test)]
#[path = "workspace_host/outline_cache_tests.rs"]
mod outline_cache_tests;

#[cfg(test)]
#[allow(clippy::items_after_test_module)] // moving the module would conflict with open branches
mod tests {
    use super::{ChatLinkKind, WorkspaceHost, device_name_on_boot, linked_worktree_root};

    fn session_row(chat: &str, device: &str, status: mast_proto::SessionStatus) -> mast_proto::Session {
        mast_proto::Session { chat_id: chat.into(), device_id: device.into(), status,
            started_at: None, updated_at: chrono::Utc::now(), last_completed_turn: None,
            awaiting_input: None, last_turn_tool_failures: None, todo_progress: None, job_wait: None }
    }

    #[test]
    fn merged_session_index_preserves_precedence_order_and_removals() {
        use super::MergedSessionIndex;
        use mast_proto::SessionStatus::{Idle, Working};
        let remote = session_row("b", "remote", Idle);
        let local = session_row("b", "device", Working);
        let other = session_row("a", "remote", Working);
        let own_registry = session_row("c", "device", Working);
        let mut index = MergedSessionIndex::default();
        assert!(index.update("device", &[remote.clone(), other.clone(), own_registry], std::slice::from_ref(&local)));
        assert_eq!(index.snapshot(), vec![other.clone(), local.clone()]);
        assert!(!index.update("device", &[remote.clone(), other.clone()], std::slice::from_ref(&local)));
        assert!(index.update("device", &[remote.clone(), other.clone()], &[]));
        assert_eq!(index.snapshot(), vec![other, remote]);
        assert!(index.update("device", &[], &[]));
        assert!(index.snapshot().is_empty());
    }

    #[tokio::test]
    async fn merged_session_watch_late_subscribe_and_disconnect() {
        use crate::{EngineCore, HarnessId, default_registry};
        use std::sync::Arc;
        let dir = tempfile::tempdir().unwrap();
        let core = EngineCore::assemble(dir.path(), Arc::new(default_registry()), HarnessId::Mock, None).unwrap();
        let row = session_row("chat", &core.device_id, mast_proto::SessionStatus::Working);
        let (sender, local) = tokio::sync::watch::channel(vec![row.clone()]);
        let mut merged = core.workspace.merged_sessions_watch(local);
        assert_eq!(*merged.borrow(), vec![row.clone()]);
        let updated = session_row("chat", &core.device_id, mast_proto::SessionStatus::Idle);
        sender.send_replace(vec![updated.clone()]);
        tokio::time::timeout(std::time::Duration::from_secs(1), merged.changed()).await.unwrap().unwrap();
        assert_eq!(*merged.borrow(), vec![updated.clone()]);
        let late = merged.clone();
        assert_eq!(*late.borrow(), vec![updated]);
        drop(merged);
        drop(late);
        tokio::time::timeout(std::time::Duration::from_secs(1), async {
            while sender.receiver_count() != 0 { tokio::task::yield_now().await; }
        }).await.unwrap();
    }

    #[tokio::test]
    async fn workflow_pack_batch_applies_instruction_after_preview() {
        use super::*;
        use crate::workflow_pack::{WorkflowPackMutationPair, plan_instruction_additions};
        use mast_proto::workflow_pack::{WorkflowPack, WorkflowPackMode, WorkflowPackScope, WORKFLOW_PACK_FORMAT, preview_instruction_import, preview_template_import};
        let dir = tempfile::tempdir().unwrap();
        let store = Arc::new(DocsStore::open(dir.path()).unwrap());
        let host = WorkspaceHost::open(store, WorkspaceHostConfig {
            device_id:"device".into(), device_name:"Test".into(), platform:"macos".into(),
            org_id:"org".into(), user_id:"user".into(), edge:None,
        }).unwrap();
        host.create_space("space", "device", "/tmp/example", None, false).unwrap();
        let snapshot = host.read(|doc| doc.work_outline_snapshot("space", true));
        let pack = WorkflowPack { format:WORKFLOW_PACK_FORMAT.into(), mode:WorkflowPackMode::Full,
            scopes:vec![WorkflowPackScope { item_path:vec![], instructions:vec!["Rule".into()] }], templates:vec![] };
        let scopes = preview_instruction_import(&pack, &snapshot).unwrap();
        let templates = preview_template_import(&pack, &snapshot).unwrap();
        let pairs: Vec<_> = plan_instruction_additions(&snapshot, &scopes, "import").unwrap().into_iter()
            .map(|addition| WorkflowPackMutationPair::new(addition.create, addition.undo)).collect();
        let actor = mast_proto::WorkOutlineActor { kind:mast_proto::WorkOutlineActorKind::User,
            device_id:"device".into(), chat_id:None, message_id:None };
        let receipt = host.apply_workflow_pack_batch("space", &pack, &scopes, &templates, &pairs, &actor, None).unwrap();
        assert_eq!(receipt.len(), 1);
        let after = host.read(|doc| doc.work_outline_snapshot("space", true));
        assert!(after.instructions.iter().any(|row| !row.archived() && row.text == "Rule"));
        assert!(host.apply_workflow_pack_batch("space", &pack, &scopes, &templates, &pairs, &actor, None).is_err());
        let id = after.instructions.iter().find(|row| !row.archived()).unwrap().id.clone();
        host.work_outline_mutate(&mast_proto::WorkOutlineMutation::UpdateWorkItemInstruction(
            mast_proto::UpdateWorkItemInstructionParams { instruction_id:id.clone(), text:"Edited".into(), operation_id:"edit".into() }
        ), &actor, &[]).unwrap();
        assert!(host.undo_workflow_pack_batch("space", &receipt, &actor, None).is_err());
        host.work_outline_mutate(&mast_proto::WorkOutlineMutation::UpdateWorkItemInstruction(
            mast_proto::UpdateWorkItemInstructionParams { instruction_id:id, text:"Rule".into(), operation_id:"revert".into() }
        ), &actor, &[]).unwrap();
        host.undo_workflow_pack_batch("space", &receipt, &actor, None).unwrap();
        let undone = host.read(|doc| doc.work_outline_snapshot("space", true));
        assert!(undone.instructions.iter().all(|row| row.archived()));
    }

    #[tokio::test]
    async fn workflow_pack_replaces_conflicts_and_templates_and_undoes_them() {
        use super::*;
        use crate::workflow_pack::*;
        use mast_proto::WorkOutlineMutation as M;
        use mast_proto::work_outline_templates::{ImportWorkItemTemplateParams, TemplateNode};
        use mast_proto::workflow_pack::*;
        let dir = tempfile::tempdir().unwrap();
        let store = Arc::new(DocsStore::open(dir.path()).unwrap());
        let host = WorkspaceHost::open(store, WorkspaceHostConfig {
            device_id: "device".into(), device_name: "Test".into(), platform: "macos".into(),
            org_id: "org".into(), user_id: "user".into(), edge: None,
        }).unwrap();
        host.create_space("space", "device", "/tmp/example", None, false).unwrap();
        let actor = mast_proto::WorkOutlineActor { kind: mast_proto::WorkOutlineActorKind::User,
            device_id: "device".into(), chat_id: None, message_id: None };
        let node = |title: &str| TemplateNode { title: title.into(), ..Default::default() };
        let import = |name: &str, body: TemplateNode, id: Option<String>, op: &str| M::ImportWorkItemTemplate(ImportWorkItemTemplateParams {
            space_id: "space".into(), name: name.into(), body, template_id: id, operation_id: op.into(),
        });
        host.work_outline_mutate(&M::CreateWorkItemInstruction(mast_proto::CreateWorkItemInstructionParams {
            space_id: "space".into(), scope: mast_proto::InstructionScope::SpaceRoot, text: "Mine".into(),
            placement: None, source: None, operation_id: "mine".into(),
        }), &actor, &[]).unwrap();
        host.work_outline_mutate(&import("Flow", node("Old"), None, "flow"), &actor, &[]).unwrap();
        let snap = || host.read(|doc| doc.work_outline_snapshot("space", true));
        let flow_id = snap().templates[0].id.clone();
        let pack = WorkflowPack { format: WORKFLOW_PACK_FORMAT.into(), mode: WorkflowPackMode::Full,
            scopes: vec![WorkflowPackScope { item_path: vec![], instructions: vec!["Theirs".into()] }],
            templates: vec![
                WorkflowPackTemplate { name: "Flow".into(), body: node("New") },
                WorkflowPackTemplate { name: "Extra".into(), body: node("X") },
            ] };
        let scopes = preview_instruction_import(&pack, &snap()).unwrap();
        let templates = preview_template_import(&pack, &snap()).unwrap();
        let none = WorkflowPackResolutions::default();
        assert!(plan_pack_operations(&snap(), &scopes, &templates, &none, "run").unwrap_err().contains("Choose"));
        let choices = WorkflowPackResolutions {
            scopes: vec![ScopeResolution { item_path: vec![], resolution: ConflictResolution::Replace }],
            templates: vec![TemplateResolution { name: "flow".into(), resolution: ConflictResolution::Replace }],
        };
        let pairs = plan_pack_operations(&snap(), &scopes, &templates, &choices, "run").unwrap();
        assert_eq!(pairs.len(), 4);
        let receipt = host.apply_workflow_pack_batch("space", &pack, &scopes, &templates, &pairs, &actor, None).unwrap();
        let after = snap();
        let live: Vec<_> = after.instructions.iter().filter(|row| !row.archived()).map(|row| row.text.as_str()).collect();
        assert_eq!(live, ["Theirs"]);
        assert_eq!(after.templates.iter().find(|t| t.id == flow_id).unwrap().body, node("New"));
        assert!(after.templates.iter().any(|t| t.name == "Extra"));
        // A later edit makes undo refuse, and nothing is half-undone.
        host.work_outline_mutate(&import("Flow", node("Edited"), Some(flow_id.clone()), "edit"), &actor, &[]).unwrap();
        assert!(host.undo_workflow_pack_batch("space", &receipt, &actor, None).is_err());
        assert_eq!(snap().templates.len(), 2);
        host.work_outline_mutate(&import("Flow", node("New"), Some(flow_id.clone()), "revert"), &actor, &[]).unwrap();
        host.undo_workflow_pack_batch("space", &receipt, &actor, None).unwrap();
        let undone = snap();
        let live: Vec<_> = undone.instructions.iter().filter(|row| !row.archived()).map(|row| row.text.as_str()).collect();
        assert_eq!(live, ["Mine"]);
        assert_eq!(undone.templates.len(), 1);
        assert_eq!(undone.templates[0].body, node("Old"));
    }

    #[tokio::test]
    async fn space_prompt_migration_preserves_existing_and_initializes_new_spaces() {
        use super::*;
        let dir = tempfile::tempdir().unwrap();
        let store = Arc::new(DocsStore::open(dir.path()).unwrap());
        let mut doc = RegistryDoc::new("test-device");
        doc.upsert_space(&Space {
            id: "existing".into(),
            device_id: "test-device".into(),
            path: "/existing".into(),
            name: None,
            git_detected: false,
            git_checked_at: None,
            checkout_id: None,
            created_at: Utc::now(),
        })
        .unwrap();
        store
            .save_snapshot(REGISTRY_DOC_ID, &doc.to_bytes().unwrap())
            .unwrap();
        let host = WorkspaceHost::open(
            store,
            WorkspaceHostConfig {
                device_id: "test-device".into(),
                device_name: "Test".into(),
                platform: "macos".into(),
                org_id: "org".into(),
                user_id: "user".into(),
                edge: None,
            },
        )
        .unwrap();
        let settings = |space: &str| {
            mast_doc::materialize_work_outline(space, &host.work_outline_inputs(space))
                .space_settings
                .pr_review_prompts
        };
        assert_eq!(
            settings("existing"),
            Some(mast_proto::PrReviewPrompts::legacy())
        );
        host.create_space("created", "test-device", "/created", None, false)
            .unwrap();
        assert_eq!(
            settings("created"),
            Some(mast_proto::PrReviewPrompts::neutral())
        );
        let automatic = host.space_for_path("/automatic").unwrap();
        assert_eq!(
            settings(&automatic),
            Some(mast_proto::PrReviewPrompts::neutral())
        );
        host.import_space_row(&Space {
            id: "imported".into(),
            device_id: "test-device".into(),
            path: "/imported".into(),
            name: None,
            git_detected: false,
            git_checked_at: None,
            checkout_id: None,
            created_at: Utc::now(),
        })
        .unwrap();
        host.inner.publish();
        assert_eq!(
            settings("imported"),
            Some(mast_proto::PrReviewPrompts::legacy())
        );
    }

    #[tokio::test]
    async fn registry_http_sync_retains_dns_cause() {
        use super::*;
        use crate::http_error::test_support::FailingDns;
        use mast_sync::RegistryTransport;

        let dns = Arc::new(FailingDns::default());
        let transport = WsDerivedRegistryTransport {
            url: Arc::new(mast_sync::StaticUrl(
                "wss://edge.invalid/registry/org/ws?token=token-secret".into(),
            )),
            client: dns.client(),
        };
        let pull = transport.fetch(0).await.unwrap_err();
        let push = transport.push("{}".into()).await.unwrap_err();
        for error in [pull, push] {
            let message = error.to_string();
            assert!(message.contains("injected DNS lookup failure"), "{message}");
            assert!(!message.contains("token-secret"), "{message}");
        }
    }

    #[tokio::test]
    async fn an_archive_is_in_the_chat_list_when_the_call_returns() {
        use super::*;

        let dir = tempfile::tempdir().unwrap();
        let host = WorkspaceHost::open(
            Arc::new(DocsStore::open(dir.path()).unwrap()),
            WorkspaceHostConfig {
                device_id: "test-device".into(),
                device_name: "Test device".into(),
                platform: "macos".into(),
                org_id: "test-org".into(),
                user_id: "test-user".into(),
                edge: None,
            },
        )
        .unwrap();
        host.create_chat("lead", None, Some("test-device"), None, None).unwrap();
        host.inner.publish();
        let chats = host.watch_chats();
        let archived = |chats: &watch::Receiver<Vec<Chat>>| {
            chats.borrow().iter().find(|chat| chat.id == "lead").map(|chat| chat.archived)
        };
        assert_eq!(archived(&chats), Some(false));
        // No await in between: the list must not wait for the background publish.
        assert!(host.set_chat_archived("lead", true).unwrap());
        assert_eq!(archived(&chats), Some(true), "a start right after the archive reads this list");
        let ingress = Mutex::new(());
        assert!(host.set_chat_archived("lead", false).unwrap());
        assert_eq!(archived(&chats), Some(false));
        assert!(host.archive_chat_unless("lead", &ingress, || false).unwrap());
        assert_eq!(archived(&chats), Some(true));
    }

    /// The archive publishes the chat list before it returns. On a registry
    /// of laptop size (hundreds of chats) that must stay cheap. Timed under
    /// the budget profile (or with MAST_LATENCY_BUDGETS set) only; other
    /// profiles just print the numbers.
    #[tokio::test]
    async fn archive_publish_stays_cheap_on_a_large_registry() {
        use super::*;

        let dir = tempfile::tempdir().unwrap();
        let host = WorkspaceHost::open(
            Arc::new(DocsStore::open(dir.path()).unwrap()),
            WorkspaceHostConfig {
                device_id: "test-device".into(),
                device_name: "Test device".into(),
                platform: "macos".into(),
                org_id: "test-org".into(),
                user_id: "test-user".into(),
                edge: None,
            },
        )
        .unwrap();
        for n in 0..500 {
            host.create_chat(&format!("chat-{n}"), None, Some("test-device"), None, None).unwrap();
        }
        host.inner.publish();
        let mut calls = Vec::new();
        for n in 0..40 {
            let started = std::time::Instant::now();
            assert!(host.set_chat_archived(&format!("chat-{}", n % 20), n < 20).unwrap());
            calls.push(started.elapsed());
        }
        calls.sort();
        let (median, max) = (calls[calls.len() / 2], calls[calls.len() - 1]);
        eprintln!("archive with publish, 500 chats: median {median:?}, max {max:?}");
        if std::env::var_os("MAST_LATENCY_BUDGETS").is_some() || std::env::var("NEXTEST_PROFILE").as_deref() == Ok("budget") {
            assert!(median < std::time::Duration::from_millis(25), "median {median:?}");
            assert!(max < std::time::Duration::from_millis(100), "max {max:?}");
        }
    }

    #[tokio::test]
    async fn presence_publish_keeps_unchanged_lists_quiet_and_late_subscribers_current() {
        use super::*;

        let dir = tempfile::tempdir().unwrap();
        let host = WorkspaceHost::open(
            Arc::new(DocsStore::open(dir.path()).unwrap()),
            WorkspaceHostConfig {
                device_id: "test-device".into(),
                device_name: "Test device".into(),
                platform: "macos".into(),
                org_id: "test-org".into(),
                user_id: "test-user".into(),
                edge: None,
            },
        )
        .unwrap();
        let chats = host.watch_chats();
        let sessions = host.watch_session_rows();
        let mut spaces = host.watch_spaces();
        let devices = host.watch_devices();

        host.inner.publish();
        assert!(!chats.has_changed().unwrap());
        assert!(!sessions.has_changed().unwrap());
        assert!(!spaces.has_changed().unwrap());
        assert!(!devices.has_changed().unwrap());
        host.inner.publish_lists(true);
        assert!(
            devices.has_changed().unwrap(),
            "presence expiry still ticks"
        );
        assert!(!chats.has_changed().unwrap());
        assert!(!sessions.has_changed().unwrap());
        assert!(!spaces.has_changed().unwrap());

        host.create_space("space", "test-device", "/project", None, false)
            .unwrap();
        host.inner.publish();
        assert!(
            spaces.has_changed().unwrap(),
            "real changes must wake readers"
        );
        assert_eq!(spaces.borrow_and_update()[0].id, "space");
        assert!(!chats.has_changed().unwrap());
        assert!(!sessions.has_changed().unwrap());
        drop(spaces);

        host.rename_space("space", Some("Renamed")).unwrap();
        host.inner.publish();
        assert_eq!(
            host.watch_spaces().borrow()[0].name.as_deref(),
            Some("Renamed")
        );
    }

    #[tokio::test]
    async fn work_outline_sweep_with_nothing_to_do_does_not_bump_the_change_counter() {
        use super::*;
        use mast_doc::{OpKind, RowOp};

        let dir = tempfile::tempdir().unwrap();
        let host = WorkspaceHost::open(
            Arc::new(DocsStore::open(dir.path()).unwrap()),
            WorkspaceHostConfig {
                device_id: "test-device".into(),
                device_name: "Test device".into(),
                platform: "macos".into(),
                org_id: "test-org".into(),
                user_id: "test-user".into(),
                edge: None,
            },
        )
        .unwrap();
        let mut changes = host.watch_changes();
        changes.borrow_and_update();
        let pending = host.registry_batches_written();

        assert_eq!(host.sweep_work_outline_orphans(), 0);
        assert!(!changes.has_changed().unwrap(), "idle sweep must be quiet");
        assert_eq!(
            host.registry_batches_written(),
            pending,
            "and write nothing"
        );

        // An orphan (its Space row never existed) is still swept and notifies.
        host.mutate(|doc| {
            let hlc = doc.mint_hlc();
            doc.write_ops(vec![RowOp {
                kind: mast_doc::KIND_WORK_ITEMS.to_owned(),
                id: "ghost-item".into(),
                op: OpKind::Upsert,
                set: Some(std::collections::BTreeMap::from([(
                    "spaceId".to_owned(),
                    serde_json::json!("ghost-space"),
                )])),
                hlc,
                clocks: None,
            }])
            .unwrap();
        });
        changes.borrow_and_update();
        assert_eq!(host.sweep_work_outline_orphans(), 1);
        assert!(changes.has_changed().unwrap(), "a real sweep notifies");
        changes.borrow_and_update();
        assert_eq!(host.sweep_work_outline_orphans(), 0);
        assert!(!changes.has_changed().unwrap());
    }

    #[tokio::test]
    async fn edge_less_host_initializes_sidebar_preferences_on_first_publish() {
        use super::*;

        let dir = tempfile::tempdir().unwrap();
        let host = WorkspaceHost::open(
            Arc::new(DocsStore::open(dir.path()).unwrap()),
            WorkspaceHostConfig {
                device_id: "test-device".into(),
                device_name: "Test device".into(),
                platform: "macos".into(),
                org_id: "test-org".into(),
                user_id: "test-user".into(),
                edge: None,
            },
        )
        .unwrap();
        let preferences = host.watch_sidebar_preferences();
        assert!(!preferences.borrow().can_edit());

        // No pin or section has been written: the first publish alone must
        // open the gate, since no room will ever report a sync.
        host.inner.publish();
        let state = preferences.borrow().clone();
        assert!(state.initialized);
        assert!(!state.synced);
        assert!(state.can_edit());
        assert!(state.revision > 0);
        host.change_sidebar_pin(&mast_proto::SidebarPinChange::Section {
            change: mast_proto::SidebarSectionChange::PinScheduled {
                task_id: "weekly".into(),
                pinned: true,
            },
        })
        .unwrap();
        assert_eq!(
            host.sidebar_preferences_snapshot().scheduled_pinned_task_ids,
            ["weekly"]
        );
    }

    #[tokio::test]
    async fn sidebar_preferences_watch_preserves_explicit_empty_state() {
        use super::*;

        let dir = tempfile::tempdir().unwrap();
        let host = WorkspaceHost::open(
            Arc::new(DocsStore::open(dir.path()).unwrap()),
            WorkspaceHostConfig {
                device_id: "test-device".into(),
                device_name: "Test device".into(),
                platform: "macos".into(),
                org_id: "test-org".into(),
                user_id: "test-user".into(),
                edge: None,
            },
        )
        .unwrap();
        let mut preferences = host.watch_sidebar_preferences();
        assert!(!preferences.borrow().initialized);

        host.change_sidebar_pin(&mast_proto::SidebarPinChange::Unpin {
            session_id: "absent".into(),
        })
        .unwrap();
        host.inner.publish();
        assert!(preferences.has_changed().unwrap());
        let state = preferences.borrow_and_update();
        assert!(state.initialized);
        assert!(!state.synced);
        assert!(state.pinned_session_ids.is_empty());
        let first_revision = state.revision;
        drop(state);
        let acknowledgement = host.sidebar_preferences_snapshot();
        assert_eq!(acknowledgement.revision, first_revision);
        assert!(
            !preferences.has_changed().unwrap(),
            "unchanged acknowledgements must not churn watches"
        );
        host.create_chat("cached", None, Some("test-device"), None, None)
            .unwrap();
        host.change_sidebar_pin(&mast_proto::SidebarPinChange::Pin {
            session_id: "cached".into(),
            after: None,
            before: None,
        })
        .unwrap();
        let acknowledgement = host.sidebar_preferences_snapshot();
        assert!(acknowledgement.revision > first_revision);
        assert_eq!(*preferences.borrow(), acknowledgement);
        host.change_sidebar_pin(&mast_proto::SidebarPinChange::Section {
            change: mast_proto::SidebarSectionChange::Create {
                id: "focus".into(),
                name: "Focus".into(),
            },
        })
        .unwrap();
        let sections = host.sidebar_preferences_snapshot();
        assert!(sections.revision > acknowledgement.revision);
        assert_eq!(sections.sections[0].name, "Focus");
        assert_eq!(*preferences.borrow(), sections);
        host.change_sidebar_pin(&mast_proto::SidebarPinChange::Section {
            change: mast_proto::SidebarSectionChange::Collapse {
                id: "focus".into(),
                collapsed: true,
            },
        })
        .unwrap();
        let collapsed = host.sidebar_preferences_snapshot();
        assert!(collapsed.revision > sections.revision);
        assert!(collapsed.sections[0].collapsed);
        assert_eq!(*preferences.borrow(), collapsed);
        let move_scheduled = |task: &str, order: &[&str]| {
            host.change_sidebar_pin(&mast_proto::SidebarPinChange::Section {
                change: mast_proto::SidebarSectionChange::MoveScheduled {
                    task_id: task.into(),
                    order: order.iter().map(|id| (*id).to_owned()).collect(),
                },
            })
        };
        assert!(collapsed.scheduled_task_order.is_empty());
        move_scheduled("b", &["b", "a"]).unwrap();
        let ordered = host.sidebar_preferences_snapshot();
        assert!(ordered.revision > collapsed.revision);
        assert_eq!(ordered.scheduled_task_order, ["b", "a"]);
        assert_eq!(*preferences.borrow(), ordered);
        // A replayed intent changes nothing visible; a bad one is refused.
        move_scheduled("b", &["b", "a"]).unwrap();
        assert_eq!(host.sidebar_preferences_snapshot().scheduled_task_order, ["b", "a"]);
        assert!(move_scheduled("b", &["a"]).is_err());
        let pin_scheduled = |task: &str, pinned: bool| {
            host.change_sidebar_pin(&mast_proto::SidebarPinChange::Section {
                change: mast_proto::SidebarSectionChange::PinScheduled {
                    task_id: task.into(),
                    pinned,
                },
            })
        };
        assert!(host.sidebar_preferences_snapshot().scheduled_pinned_task_ids.is_empty());
        pin_scheduled("a", true).unwrap();
        let pinned = host.sidebar_preferences_snapshot();
        assert_eq!(pinned.scheduled_pinned_task_ids, ["a"]);
        assert_eq!(pinned.scheduled_task_order, ["b", "a"]);
        assert_eq!(*preferences.borrow(), pinned);
        pin_scheduled("a", true).unwrap();
        assert_eq!(host.sidebar_preferences_snapshot().revision, pinned.revision);
        pin_scheduled("a", false).unwrap();
        assert!(host.sidebar_preferences_snapshot().scheduled_pinned_task_ids.is_empty());
        assert!(pin_scheduled("bad id", true).is_err());
    }

    #[test]
    fn sidebar_preferences_projection_is_sticky_on_sync_and_scopes_local_handoffs() {
        use super::*;

        let mut doc = RegistryDoc::new("test-device");
        doc.claim_chat("c-old", None, Some("space-1"), Utc::now());
        doc.claim_chat("c-new", None, Some("space-1"), Utc::now());
        doc.hand_off_chat_children("c-old", "c-new", "c-old", 1)
            .unwrap();
        doc.complete_user_chat_hand_off("c-old", "c-new", "c-new", "op-ho", None, false)
            .unwrap();

        let local = project_sidebar_preferences(&doc, true, false, None).unwrap();
        assert_eq!(local.revision, 0);
        assert!(!local.synced);
        assert_eq!(local.local_handoffs.len(), 1);
        assert_eq!(local.local_handoffs[0].source, "c-old");
        assert_eq!(local.local_handoffs[0].successor, "c-new");

        // Unchanged state yields None (zero revision bump).
        assert_eq!(project_sidebar_preferences(&doc, true, false, Some(&local)), None);

        // Synced readiness transitions false -> true and is sticky thereafter.
        let synced = project_sidebar_preferences(&doc, true, true, Some(&local)).unwrap();
        assert!(synced.synced);
        assert_eq!(synced.revision, 1);
        assert_eq!(
            project_sidebar_preferences(&doc, true, false, Some(&synced)),
            None,
            "sticky synced readiness must not regress or bump revision"
        );

        // Edge-backed hosts omit local handoffs while preserving the rest.
        let edge = project_sidebar_preferences(&doc, false, false, None).unwrap();
        assert_eq!(edge.revision, 0);
        assert!(edge.local_handoffs.is_empty());
    }

    #[tokio::test]
    async fn sidebar_preferences_preserve_offline_pin_order_and_zero_revision_on_unchanged_republish() {
        use super::*;

        let dir = tempfile::tempdir().unwrap();
        let store = Arc::new(DocsStore::open(dir.path()).unwrap());
        let config = || WorkspaceHostConfig {
            device_id: "test-device".into(),
            device_name: "Test device".into(),
            platform: "linux".into(),
            org_id: "test-org".into(),
            user_id: "test-user".into(),
            edge: None,
        };
        let host = WorkspaceHost::open(store.clone(), config()).unwrap();
        for id in ["c1", "c2", "c3"] {
            host.create_chat(id, None, Some("test-device"), None, None)
                .unwrap();
        }
        host.change_sidebar_pin(&mast_proto::SidebarPinChange::Pin {
            session_id: "c1".into(),
            after: None,
            before: None,
        })
        .unwrap();
        host.change_sidebar_pin(&mast_proto::SidebarPinChange::Pin {
            session_id: "c3".into(),
            after: None,
            before: Some("c1".into()),
        })
        .unwrap();
        host.change_sidebar_pin(&mast_proto::SidebarPinChange::Pin {
            session_id: "c2".into(),
            after: Some("c3".into()),
            before: Some("c1".into()),
        })
        .unwrap();

        let mut prefs = host.watch_sidebar_preferences();
        let snap = host.sidebar_preferences_snapshot();
        assert_eq!(snap.pinned_session_ids, ["c3", "c2", "c1"]);
        assert!(snap.initialized);
        prefs.borrow_and_update();

        // Repeated unchanged publish neither bumps revision nor wakes watchers.
        host.inner.publish();
        assert_eq!(host.sidebar_preferences_snapshot().revision, snap.revision);
        assert!(!prefs.has_changed().unwrap());

        // Persist and reopen: startup projection preserves exact offline pin order
        // at revision 0, and unchanged republish stays at revision 0.
        host.inner.persist_snapshot().unwrap();
        drop(host);
        let reopened = WorkspaceHost::open(store, config()).unwrap();
        let mut reopened_watch = reopened.watch_sidebar_preferences();
        {
            let initial = reopened_watch.borrow_and_update();
            assert_eq!(initial.revision, 0);
            assert!(initial.initialized);
            assert_eq!(initial.pinned_session_ids, ["c3", "c2", "c1"]);
        }
        reopened.inner.publish();
        assert_eq!(reopened.sidebar_preferences_snapshot().revision, 0);
        assert!(!reopened_watch.has_changed().unwrap());
    }

    /// A pin is a debounced registry write: quitting must flush it, and a host
    /// reopened on the same stores must see it. The ui-driver's `restart` step
    /// relies on this (`Session::shutdown_engine`).
    #[tokio::test]
    async fn a_scheduled_pin_survives_shutdown_and_reopen() {
        use super::*;

        let dir = tempfile::tempdir().unwrap();
        let store = Arc::new(DocsStore::open(dir.path()).unwrap());
        let config = || WorkspaceHostConfig {
            device_id: "test-device".into(),
            device_name: "Test device".into(),
            platform: "linux".into(),
            org_id: "test-org".into(),
            user_id: "test-user".into(),
            edge: None,
        };
        let host = WorkspaceHost::open(store.clone(), config()).unwrap();
        let pin = |task: &str, pinned: bool| mast_proto::SidebarPinChange::Section {
            change: mast_proto::SidebarSectionChange::PinScheduled {
                task_id: task.into(),
                pinned,
            },
        };
        host.change_sidebar_pin(&pin("weekly", true)).unwrap();
        host.change_sidebar_pin(&pin("daily", true)).unwrap();
        host.change_sidebar_pin(&pin("daily", false)).unwrap();
        // Graceful teardown, as the app's quit handler runs it; no explicit
        // persist, so only the shutdown flush can have written the pins.
        host.shutdown();
        drop(host);

        let reopened = WorkspaceHost::open(store, config()).unwrap();
        assert_eq!(
            reopened.sidebar_preferences_snapshot().scheduled_pinned_task_ids,
            ["weekly"]
        );
    }

    #[tokio::test]
    async fn a_draft_edited_after_the_attempt_survives_recording_and_the_record_keeps_the_sent_text() {
        use crate::pr_dash::SubmitLedger;
        use mast_proto::{PostedReview, ReviewEvent, ReviewSide, SubmitReviewComment};
        let (_dir, host) = linkable_test_host();
        let target = "pr:o/r#7";
        let draft = |id: &str, body: &str| mast_proto::ReviewDraft {
            id: id.into(), target: target.into(), body: body.into(), source: mast_proto::ReviewDraftSource::User, created_at: 1,
            anchor: mast_proto::ReviewAnchor { file: "a.rs".into(), side: ReviewSide::Right, start_line: 3, end_line: 3, hunk_hash: None },
            line_hash: None, end_line_hash: None,
        };
        let sent = |id: &str, body: &str| SubmitReviewComment {
            draft_id: id.into(), path: "a.rs".into(), line: 3, side: ReviewSide::Right, start_line: None, start_side: None,
            body: body.into(), line_text: String::new(), start_text: String::new(), context: vec![],
        };
        let nonce = host.ensure_nonce(target).unwrap();
        // The attempt saves the text as sent, before the POST.
        host.save_attempt(target, &nonce, &[sent("a", "as sent"), sent("b", "as sent b")]).unwrap();
        // The reviewer edits "a" and deletes "b" before the retry that finds the marker.
        host.put_review_drafts(target, &[draft("a", "edited later")]).unwrap();
        let saved = host.attempt(target, &nonce).expect("the attempt survives");
        let review = PostedReview {
            review_id: 9, url: "u".into(), event: ReviewEvent::Comment, body: String::new(), posted_at: 1,
            comments: saved, nonce: Some(nonce.clone()),
        };
        let outcome = host.record_posted_review(target, &review, true).unwrap();
        assert_eq!(outcome.edited_kept, 1);
        assert_eq!(host.review_drafts(target).iter().map(|d| d.body.as_str()).collect::<Vec<_>>(), ["edited later"]);
        assert_eq!(host.posted_reviews(target)[0].comments[0].body, "as sent");
        assert!(host.attempt(target, &nonce).is_none(), "a confirmed record consumes the attempt");
        assert!(host.nonce_recorded(target, &nonce));
    }

    /// Shared setup for the `set_chat_link` precedence/set-clear tests below:
    /// a fresh workspace with one chat row, ready to link.
    fn linkable_test_host() -> (tempfile::TempDir, WorkspaceHost) {
        use super::*;
        let dir = tempfile::tempdir().unwrap();
        let host = WorkspaceHost::open(
            Arc::new(DocsStore::open(dir.path()).unwrap()),
            WorkspaceHostConfig {
                device_id: "test-device".into(),
                device_name: "Test device".into(),
                platform: "macos".into(),
                org_id: "test-org".into(),
                user_id: "test-user".into(),
                edge: None,
            },
        )
        .unwrap();
        host.create_chat("c1", None, Some("test-device"), None, None)
            .unwrap();
        (dir, host)
    }

    #[tokio::test]
    async fn scheduled_chat_creation_recovers_missing_metadata_once() {
        let (dir, host) = linkable_test_host();
        let original = host.chat("c1").unwrap().unwrap();
        assert!(original.scheduled_task_info.is_none());
        let config = mast_proto::ChatConfig {
            harness: mast_proto::HarnessId::Mock,
            model: None,
            reasoning: None,
            model_options: Default::default(),
            sandbox: mast_proto::SandboxLevel::WorkspaceWrite,
            auto_approve: false,
            approval_rules: false,
        };
        let task = mast_proto::ScheduledChat {
            task_id: "daily".into(),
            task_name: "Daily".into(),
            run_id: "occurrence".into(),
            output: mast_proto::ScheduledTaskOutput::Background,
            ..Default::default()
        };
        let create = |task| {
            host.create_scheduled_chat(
                "c1",
                None,
                config.clone(),
                dir.path().to_string_lossy().into_owned(),
                task,
                None,
            )
            .unwrap();
        };

        create(task.clone());
        let recovered = host.chat("c1").unwrap().unwrap();
        assert_eq!(recovered.created_at, original.created_at);
        assert_eq!(recovered.scheduled_task.as_deref(), Some("Daily"));
        assert_eq!(recovered.scheduled_task_info.as_ref(), Some(&task));
        let row = host.registry_row(mast_doc::KIND_CHATS, "c1").unwrap();

        create(mast_proto::ScheduledChat {
            task_name: "Changed task name".into(),
            ..task
        });
        assert_eq!(host.registry_row(mast_doc::KIND_CHATS, "c1"), Some(row));
    }

    #[tokio::test]
    async fn branch_review_marks_are_inherited_once() {
        let (_dir, host) = linkable_test_host();
        let mut branch = mast_proto::DiffReviewState {
            target: "branch:owner/repo#feature".into(),
            head_sha: Some("abc".into()),
            ..Default::default()
        };
        branch.viewed_hunks.insert("a".repeat(64));
        branch.viewed_files.insert("changed.rs".into());
        host.put_diff_review_state(&branch).unwrap();
        let mut inherited = host.inherit_diff_review_state("pr:owner/repo#42", &branch.target).unwrap().unwrap();
        assert_eq!(inherited.viewed_hunks, branch.viewed_hunks);
        assert!(inherited.viewed_files.is_empty());
        inherited.viewed_hunks.clear();
        host.put_diff_review_state(&inherited).unwrap();
        assert!(host.inherit_diff_review_state(&inherited.target, &branch.target).unwrap().unwrap().viewed_hunks.is_empty());
    }

    #[tokio::test]
    async fn diff_review_state_roundtrip_in_workspace_host() {
        let (_dir, host) = linkable_test_host();
        let mut state = mast_proto::DiffReviewState {
            target: "pr:owner/repo#42".into(),
            head_sha: Some("abc".into()),
            ..Default::default()
        };
        state.viewed_hunks.insert("a".repeat(64));
        assert!(host.put_diff_review_state(&state).unwrap());
        assert_eq!(host.diff_review_state(&state.target).unwrap(), Some(state.clone()));
        assert!(host.delete_diff_review_state(&state.target).unwrap());
        assert_eq!(host.diff_review_state(&state.target).unwrap(), None);
    }

    #[tokio::test]
    async fn set_chat_link_precedence_manual_is_not_clobbered_by_mined_writes() {
        use mast_proto::ChatLinkSource;
        let (_dir, host) = linkable_test_host();

        assert!(
            host.set_chat_link(
                "c1",
                ChatLinkKind::Pr,
                Some("https://github.com/acme/widgets/pull/1"),
                ChatLinkSource::Manual,
            )
            .unwrap()
        );

        // A different mined URL is an additional link, not an attempted
        // overwrite of the manual one.
        assert!(
            host.set_chat_link(
                "c1",
                ChatLinkKind::Pr,
                Some("https://github.com/acme/widgets/pull/2"),
                ChatLinkSource::CreatedInChat,
            )
            .unwrap()
        );
        // Per-URL precedence still protects the manual link itself, including
        // canonical spellings of the same GitHub URL.
        assert!(
            !host
                .set_chat_link(
                    "c1",
                    ChatLinkKind::Pr,
                    Some("http://github.com/ACME/WIDGETS/pull/1/files"),
                    ChatLinkSource::Mentioned,
                )
                .unwrap()
        );
        let links = host.chat_pr_links("c1").unwrap();
        assert_eq!(links.len(), 2);
        assert_eq!(links[0].source, ChatLinkSource::Manual);
        let chat = host.chat("c1").unwrap().unwrap();
        assert_eq!(
            chat.linked_pr_url.as_deref(),
            Some("https://github.com/acme/widgets/pull/1")
        );
        assert_eq!(chat.linked_pr_source, Some(ChatLinkSource::Manual));
    }

    #[tokio::test]
    async fn set_chat_link_precedence_created_in_chat_beats_mentioned_but_not_manual() {
        use mast_proto::ChatLinkSource;
        let (_dir, host) = linkable_test_host();

        assert!(
            host.set_chat_link(
                "c1",
                ChatLinkKind::Pr,
                Some("https://github.com/acme/widgets/pull/1"),
                ChatLinkSource::CreatedInChat,
            )
            .unwrap()
        );

        // A later `mentioned` write for the same canonical URL cannot
        // downgrade the created-in-chat source.
        assert!(
            !host
                .set_chat_link(
                    "c1",
                    ChatLinkKind::Pr,
                    Some("github.com/acme/widgets/pull/1"),
                    ChatLinkSource::Mentioned,
                )
                .unwrap()
        );
        let chat = host.chat("c1").unwrap().unwrap();
        assert_eq!(
            chat.linked_pr_url.as_deref(),
            Some("https://github.com/acme/widgets/pull/1")
        );
        assert_eq!(chat.linked_pr_source, Some(ChatLinkSource::CreatedInChat));

        // Another created PR is retained alongside it.
        assert!(
            host.set_chat_link(
                "c1",
                ChatLinkKind::Pr,
                Some("https://github.com/acme/widgets/pull/3"),
                ChatLinkSource::CreatedInChat,
            )
            .unwrap()
        );
        assert_eq!(host.chat_pr_links("c1").unwrap().len(), 2);

        // Manual adds a third link and becomes the deterministic legacy
        // primary without removing either created PR.
        assert!(
            host.set_chat_link(
                "c1",
                ChatLinkKind::Pr,
                Some("https://github.com/acme/widgets/pull/4"),
                ChatLinkSource::Manual,
            )
            .unwrap()
        );
        let chat = host.chat("c1").unwrap().unwrap();
        assert_eq!(
            chat.linked_pr_url.as_deref(),
            Some("https://github.com/acme/widgets/pull/4")
        );
        assert_eq!(chat.linked_pr_source, Some(ChatLinkSource::Manual));
        assert_eq!(host.chat_pr_links("c1").unwrap().len(), 3);
    }

    #[tokio::test]
    async fn set_chat_link_clear_is_manual_only() {
        use mast_proto::ChatLinkSource;
        let (_dir, host) = linkable_test_host();

        host.set_chat_link(
            "c1",
            ChatLinkKind::Pr,
            Some("url-1"),
            ChatLinkSource::Mentioned,
        )
        .unwrap();

        // A mined "clear" attempt (value: None, non-manual source) is
        // refused outright — mining never removes a link.
        assert!(
            !host
                .set_chat_link("c1", ChatLinkKind::Pr, None, ChatLinkSource::Mentioned)
                .unwrap()
        );
        assert!(
            !host
                .set_chat_link("c1", ChatLinkKind::Pr, None, ChatLinkSource::CreatedInChat)
                .unwrap()
        );
        let chat = host.chat("c1").unwrap().unwrap();
        assert_eq!(chat.linked_pr_url.as_deref(), Some("url-1"));

        // A manual clear works and drops the source too — "absent = fall
        // back to inference", not "absent with a stale source".
        assert!(
            host.set_chat_link("c1", ChatLinkKind::Pr, None, ChatLinkSource::Manual)
                .unwrap()
        );
        let chat = host.chat("c1").unwrap().unwrap();
        assert!(chat.linked_pr_url.is_none());
        assert!(chat.linked_pr_source.is_none());
    }

    #[tokio::test]
    async fn remove_chat_pr_link_is_targeted_and_legacy_rows_fall_back() {
        use mast_proto::ChatLinkSource;
        let (_dir, host) = linkable_test_host();

        // Simulate a pre-collection registry row.
        host.mutate(|doc| {
            doc.set_chat_pr_link(
                "c1",
                Some("github.com/acme/widgets/pull/1"),
                Some(ChatLinkSource::Mentioned),
            )
        })
        .unwrap();
        assert_eq!(
            host.chat_pr_links("c1").unwrap()[0].url,
            "https://github.com/acme/widgets/pull/1"
        );

        host.add_chat_pr_link(
            "c1",
            "https://github.com/acme/widgets/pull/2",
            ChatLinkSource::Manual,
        )
        .unwrap();
        assert_eq!(host.chat_pr_links("c1").unwrap().len(), 2);
        assert!(
            host.remove_chat_pr_link("c1", "http://github.com/ACME/WIDGETS/pull/1/files")
                .unwrap()
        );
        let links = host.chat_pr_links("c1").unwrap();
        assert_eq!(links.len(), 1);
        assert_eq!(links[0].url, "https://github.com/acme/widgets/pull/2");
    }

    #[tokio::test]
    async fn set_chat_link_the_pr_and_ticket_slots_are_independent() {
        use mast_proto::ChatLinkSource;
        let (_dir, host) = linkable_test_host();

        host.set_chat_link(
            "c1",
            ChatLinkKind::Pr,
            Some("pr-url"),
            ChatLinkSource::Manual,
        )
        .unwrap();
        host.set_chat_link(
            "c1",
            ChatLinkKind::Ticket,
            Some("ENG-1"),
            ChatLinkSource::Mentioned,
        )
        .unwrap();
        let chat = host.chat("c1").unwrap().unwrap();
        assert_eq!(chat.linked_pr_url.as_deref(), Some("pr-url"));
        assert_eq!(chat.linked_pr_source, Some(ChatLinkSource::Manual));
        assert_eq!(chat.linked_ticket_id.as_deref(), Some("ENG-1"));
        assert_eq!(chat.linked_ticket_source, Some(ChatLinkSource::Mentioned));

        // Clearing the PR slot must not touch the ticket slot.
        host.set_chat_link("c1", ChatLinkKind::Pr, None, ChatLinkSource::Manual)
            .unwrap();
        let chat = host.chat("c1").unwrap().unwrap();
        assert!(chat.linked_pr_url.is_none());
        assert_eq!(chat.linked_ticket_id.as_deref(), Some("ENG-1"));
    }

    #[tokio::test]
    async fn set_chat_link_on_a_missing_chat_row_is_a_quiet_no_op() {
        use mast_proto::ChatLinkSource;
        let (_dir, host) = linkable_test_host();
        assert!(
            !host
                .set_chat_link(
                    "no-such-chat",
                    ChatLinkKind::Pr,
                    Some("url"),
                    ChatLinkSource::Manual
                )
                .unwrap()
        );
    }

    #[test]
    fn boot_repairs_the_legacy_unknown_device_sentinel() {
        assert_eq!(
            device_name_on_boot(Some("unknown-device"), "MacBook Pro"),
            "MacBook Pro"
        );
    }

    #[test]
    fn boot_preserves_a_user_selected_device_name() {
        assert_eq!(
            device_name_on_boot(Some("Work laptop"), "MacBook Pro"),
            "Work laptop"
        );
    }

    #[test]
    fn linked_worktree_resolves_to_the_checkout_root() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("proj");
        let wt = dir.path().join("clever-ember");
        let admin = root.join(".git").join("worktrees").join("clever-ember");
        std::fs::create_dir_all(&admin).unwrap();
        std::fs::write(admin.join("commondir"), "../..\n").unwrap();
        std::fs::create_dir_all(&wt).unwrap();
        std::fs::write(
            wt.join(".git"),
            format!(
                "gitdir: {}\n",
                root.join(".git/worktrees/clever-ember").display()
            ),
        )
        .unwrap();
        assert_eq!(
            linked_worktree_root(&wt).as_deref(),
            Some(root.to_str().unwrap())
        );
    }

    #[test]
    fn primary_checkouts_and_plain_folders_resolve_to_none() {
        let dir = tempfile::tempdir().unwrap();
        // Primary checkout: `.git` is a directory.
        let primary = dir.path().join("primary");
        std::fs::create_dir_all(primary.join(".git")).unwrap();
        assert_eq!(linked_worktree_root(&primary), None);
        // Not a repo at all.
        let plain = dir.path().join("plain");
        std::fs::create_dir_all(&plain).unwrap();
        assert_eq!(linked_worktree_root(&plain), None);
        // A `.git` file pointing somewhere that is not `<root>/.git/worktrees/<name>`.
        let odd = dir.path().join("odd");
        std::fs::create_dir_all(&odd).unwrap();
        std::fs::write(odd.join(".git"), "gitdir: /somewhere/else\n").unwrap();
        assert_eq!(linked_worktree_root(&odd), None);
    }

    /// A worktree folder at `wt` whose `.git` file points into
    /// `<git_dir>/worktrees/<name>`, laid out as `git worktree add` does:
    /// symlinks resolved in the `gitdir:` line, `commondir` in the admin dir.
    fn link_worktree(git_dir: &std::path::Path, wt: &std::path::Path) {
        let name = wt.file_name().unwrap();
        let admin = git_dir.join("worktrees").join(name);
        std::fs::create_dir_all(&admin).unwrap();
        std::fs::write(admin.join("commondir"), "../..\n").unwrap();
        std::fs::create_dir_all(wt).unwrap();
        let admin = std::fs::canonicalize(&admin).unwrap();
        std::fs::write(wt.join(".git"), format!("gitdir: {}\n", admin.display())).unwrap();
    }

    #[test]
    fn submodule_worktrees_resolve_to_the_submodule_checkout() {
        let dir = tempfile::tempdir().unwrap();
        let ws = std::fs::canonicalize(dir.path()).unwrap().join("workspace");
        let module = ws.join(".git/modules/flagship");
        let wt = ws.join(".worktrees/flagship-x");
        link_worktree(&module, &wt);
        let expected = ws.join("flagship");

        // `extensions.worktreeConfig` repos keep `core.worktree` here.
        std::fs::write(
            module.join("config.worktree"),
            "[core]\n\tworktree = ../../../flagship\n",
        )
        .unwrap();
        assert_eq!(
            linked_worktree_root(&wt).as_deref(),
            Some(expected.to_str().unwrap())
        );

        std::fs::remove_file(module.join("config.worktree")).unwrap();
        std::fs::write(
            module.join("config"),
            "[core]\n\tbare = false\n[remote \"origin\"]\n\tworktree = /wrong\n",
        )
        .unwrap();
        assert_eq!(
            linked_worktree_root(&wt).as_deref(),
            Some(expected.to_str().unwrap()),
            "no core.worktree: the modules/ layout names the checkout"
        );

        // The submodule's own primary checkout is not a linked worktree.
        std::fs::create_dir_all(&expected).unwrap();
        std::fs::write(
            expected.join(".git"),
            format!("gitdir: {}\n", module.display()),
        )
        .unwrap();
        assert_eq!(linked_worktree_root(&expected), None);
    }

    #[test]
    fn nested_submodule_worktrees_follow_the_modules_layout() {
        let dir = tempfile::tempdir().unwrap();
        let base = std::fs::canonicalize(dir.path()).unwrap();
        let ws = base.join("workspace");
        let wt = base.join("wt");
        link_worktree(&ws.join(".git/modules/a/modules/b"), &wt);
        assert_eq!(
            linked_worktree_root(&wt).as_deref(),
            Some(ws.join("a/b").to_str().unwrap())
        );

        // A submodule checked out at a path with a `worktrees` segment is a
        // primary checkout: its git dir has no `commondir`.
        let primary = ws.join("tools/worktrees/x");
        let module = ws.join(".git/modules/tools/worktrees/x");
        std::fs::create_dir_all(&module).unwrap();
        std::fs::create_dir_all(&primary).unwrap();
        std::fs::write(
            primary.join(".git"),
            format!("gitdir: {}\n", module.display()),
        )
        .unwrap();
        assert_eq!(linked_worktree_root(&primary), None);
    }

    fn space_at(id: &str, device_id: &str, path: &std::path::Path) -> super::Space {
        super::Space {
            id: id.into(),
            device_id: device_id.into(),
            path: path.to_string_lossy().into_owned(),
            name: None,
            git_detected: true,
            git_checked_at: None,
            checkout_id: None,
            created_at: super::Utc::now(),
        }
    }

    #[cfg(unix)]
    #[test]
    fn worktrees_belong_to_the_closest_space_at_or_above_their_checkout() {
        use super::{SpaceHome, space_home};
        let dir = tempfile::tempdir().unwrap();
        let real = std::fs::canonicalize(dir.path()).unwrap().join("real");
        // Spaces are stored as entered, here through a symlink; git's
        // `gitdir:` lines name the resolved paths.
        let alias = dir.path().join("alias");
        std::fs::create_dir_all(&real).unwrap();
        std::os::unix::fs::symlink(&real, &alias).unwrap();
        let ws = real.join("workspace");
        let module_wt = ws.join(".worktrees/flagship-x");
        link_worktree(&ws.join(".git/modules/flagship"), &module_wt);
        let mast = real.join("mast");
        let mast_wt = mast.join(".worktrees/feature");
        link_worktree(&mast.join(".git"), &mast_wt);
        let outside_wt = real.parent().unwrap().join("outside/feature");
        link_worktree(&mast.join(".git"), &outside_wt);
        let s = |p: &std::path::Path| p.to_str().unwrap().to_string();
        let existing = |id: &str| SpaceHome::Existing(id.into());

        let mut spaces = vec![
            space_at("ws", "dev", &alias.join("workspace")),
            space_at("phantom", "dev", &mast_wt),
            space_at("peer-mast", "peer", &mast),
            space_at("root", "dev", std::path::Path::new("/")),
            space_at("real", "dev", &real),
        ];
        // No `flagship` Space: the submodule worktree climbs to `workspace`,
        // matched through the symlink.
        assert_eq!(space_home(&spaces, "dev", &s(&module_wt)), existing("ws"));
        // A Space at the worktree path itself is never the home, another
        // device's Space at the checkout doesn't count, and the climb stops
        // at the closest Space holding the worktree.
        assert_eq!(space_home(&spaces, "dev", &s(&mast_wt)), existing("real"));
        spaces.retain(|space| space.id != "real");
        // Never a broad root like `/`, whatever it holds.
        assert_eq!(
            space_home(&spaces, "dev", &s(&mast_wt)),
            SpaceHome::New(s(&mast))
        );
        spaces.push(space_at("mast", "dev", &alias.join("mast")));
        assert_eq!(space_home(&spaces, "dev", &s(&mast_wt)), existing("mast"));
        // With a `flagship` Space too, a flagship worktree started from
        // `workspace` stays there; one started inside flagship goes to it.
        spaces.push(space_at("flagship", "dev", &ws.join("flagship")));
        assert_eq!(space_home(&spaces, "dev", &s(&module_wt)), existing("ws"));
        let inner_wt = ws.join("flagship/.claude/worktrees/inner");
        link_worktree(&ws.join(".git/modules/flagship"), &inner_wt);
        assert_eq!(
            space_home(&spaces, "dev", &s(&inner_wt)),
            existing("flagship")
        );

        // No Space holds a worktree outside every Space: the checkout's own
        // Space, never a Space above it.
        let only_above = vec![space_at("real", "dev", &real)];
        assert_eq!(
            space_home(&only_above, "dev", &s(&outside_wt)),
            SpaceHome::New(s(&mast))
        );
        assert_eq!(
            space_home(&spaces, "dev", &s(&outside_wt)),
            existing("mast")
        );

        // A deleted worktree still maps to the folder holding its worktrees.
        let gone = ws.join(".worktrees/flagship/long-gone");
        assert_eq!(space_home(&spaces, "dev", &s(&gone)), existing("ws"));
        let gone = ws.join(".claude/worktrees/long-gone");
        assert_eq!(space_home(&spaces, "dev", &s(&gone)), existing("ws"));
        // Anything else is matched exactly, as stored.
        let stored = alias.join("mast");
        assert_eq!(space_home(&spaces, "dev", &s(&stored)), existing("mast"));
        assert_eq!(
            space_home(&spaces, "dev", &s(&mast)),
            SpaceHome::New(s(&mast))
        );
        let plain = real.join("plain");
        assert_eq!(
            space_home(&spaces, "dev", &s(&plain)),
            SpaceHome::New(s(&plain))
        );
    }

    #[tokio::test]
    async fn worktree_spaces_fold_into_their_checkout_space() {
        use super::*;
        let dir = tempfile::tempdir().unwrap();
        let base = std::fs::canonicalize(dir.path()).unwrap();
        let repo = base.join("mast");
        let live_wt = repo.join(".worktrees/live");
        link_worktree(&repo.join(".git"), &live_wt);
        let gone_wt = repo.join(".worktrees/gone");
        let ws = base.join("workspace");
        let module_wt = ws.join(".worktrees/flagship-x");
        link_worktree(&ws.join(".git/modules/flagship"), &module_wt);
        let blocked_wt = repo.join(".worktrees/blocked");
        link_worktree(&repo.join(".git"), &blocked_wt);

        let store = Arc::new(DocsStore::open(dir.path().join("store")).unwrap());
        let mut doc = RegistryDoc::new("test-device");
        let prompts = mast_proto::PrReviewPrompts::neutral();
        for (id, path) in [
            ("repo", repo.as_path()),
            ("live", live_wt.as_path()),
            ("gone", gone_wt.as_path()),
            ("module", module_wt.as_path()),
            ("blocked", blocked_wt.as_path()),
        ] {
            doc.create_space_with_pr_prompts(&space_at(id, "test-device", path), &prompts)
                .unwrap();
        }
        for (chat, space, cwd) in [
            ("c-live", "live", &live_wt),
            ("c-gone", "gone", &gone_wt),
            ("c-module", "module", &module_wt),
            ("c-blocked", "blocked", &blocked_wt),
        ] {
            doc.claim_chat(chat, cwd.to_str(), Some(space), Utc::now());
        }
        doc.apply_work_outline_mutation(
            &mast_proto::work_outline::WorkOutlineMutation::CreateWorkItem(
                mast_proto::work_outline::CreateWorkItemParams {
                    space_id: "blocked".into(),
                    parent_work_item_id: None,
                    placement: mast_proto::work_outline::WorkOutlinePlacement::Last,
                    title: "Keeps its Space".into(),
                    description: None,
                    status: None,
                    operation_id: "op-blocked".into(),
                },
            ),
            &mast_proto::work_outline::WorkOutlineActor {
                kind: mast_proto::work_outline::WorkOutlineActorKind::User,
                device_id: "test-device".into(),
                chat_id: None,
                message_id: None,
            },
            1_700_000_000_000,
        )
        .unwrap();
        store
            .save_snapshot(REGISTRY_DOC_ID, &doc.to_bytes().unwrap())
            .unwrap();
        let host = WorkspaceHost::open(
            store,
            WorkspaceHostConfig {
                device_id: "test-device".into(),
                device_name: "Test".into(),
                platform: "macos".into(),
                org_id: "org".into(),
                user_id: "user".into(),
                edge: None,
            },
        )
        .unwrap();

        assert_eq!(host.fold_worktree_spaces(&Default::default()), 3);
        let spaces = host.read(|doc| doc.read_spaces()).unwrap();
        let module_home = spaces
            .iter()
            .find(|s| s.path == ws.join("flagship").to_str().unwrap())
            .expect("the submodule checkout gets a Space")
            .id
            .clone();
        let mut ids: Vec<&str> = spaces.iter().map(|s| s.id.as_str()).collect();
        ids.retain(|id| *id != module_home);
        ids.sort();
        assert_eq!(ids, ["blocked", "repo"]);
        let space_of = |chat: &str| host.chat(chat).unwrap().unwrap().space_id.unwrap();
        assert_eq!(space_of("c-live"), "repo");
        assert_eq!(space_of("c-gone"), "repo");
        assert_eq!(space_of("c-module"), module_home);
        assert_eq!(space_of("c-blocked"), "blocked");
        assert_eq!(
            host.chat("c-live").unwrap().unwrap().cwd.as_deref(),
            live_wt.to_str()
        );

        // Idempotent, and new chats in the worktree skip the leftover Space.
        assert_eq!(host.fold_worktree_spaces(&Default::default()), 0);
        host.claim_chat("c-new", blocked_wt.to_str()).unwrap();
        assert_eq!(space_of("c-new"), "repo");

        // A worktree chat that lands after its Space was folded is re-homed;
        // any other orphan is left to the sweep.
        host.mutate(|doc| {
            doc.claim_chat("c-late", live_wt.to_str(), Some("live"), Utc::now());
            doc.claim_chat("c-plain", base.to_str(), Some("live"), Utc::now());
        });
        assert!(host.rehome_worktree_chat(&host.chat("c-late").unwrap().unwrap()));
        assert_eq!(space_of("c-late"), "repo");
        assert!(!host.rehome_worktree_chat(&host.chat("c-plain").unwrap().unwrap()));
        assert_eq!(space_of("c-plain"), "live");

        // A worktree whose home Space doesn't exist (the user deleted it) is
        // left to the sweep rather than bringing a Space back.
        let other_wt = base.join("other/.worktrees/x");
        link_worktree(&base.join("other/.git"), &other_wt);
        host.mutate(|doc| {
            doc.claim_chat("c-homeless", other_wt.to_str(), Some("live"), Utc::now());
        });
        let before = host.read(|doc| doc.read_spaces()).unwrap().len();
        assert!(!host.rehome_worktree_chat(&host.chat("c-homeless").unwrap().unwrap()));
        assert_eq!(host.read(|doc| doc.read_spaces()).unwrap().len(), before);
    }

    #[test]
    fn worktrees_made_from_a_broad_root_belong_to_no_home_space() {
        use super::{SpaceHome, space_home};
        let home = crate::repos::home_dir();
        let gone = home.join(".claude/worktrees/mast-test-long-gone-worktree");
        assert!(!gone.exists());
        let spaces = vec![space_at("home", "dev", &home)];
        let gone = gone.to_str().unwrap();
        assert_eq!(
            space_home(&spaces, "dev", gone),
            SpaceHome::New(gone.into())
        );
    }
}

impl crate::pr_dash::SubmitLedger for WorkspaceHost {
    fn ensure_nonce(&self, target: &str) -> Result<String, String> {
        self.ensure_review_nonce(target).map_err(|e| e.to_string())
    }
    fn nonce_recorded(&self, target: &str, nonce: &str) -> bool {
        self.posted_reviews(target).iter().any(|r| r.nonce.as_deref() == Some(nonce))
    }
    fn renew_nonce(&self, target: &str, expected: &str) -> Result<String, String> {
        self.renew_review_nonce(target, expected).map_err(|e| e.to_string())
    }
    fn save_attempt(&self, target: &str, nonce: &str, comments: &[mast_proto::SubmitReviewComment]) -> Result<(), String> {
        self.save_review_attempt(target, nonce, comments).map_err(|e| e.to_string())
    }
    fn attempt(&self, target: &str, nonce: &str) -> Option<Vec<mast_proto::SubmitReviewComment>> {
        self.read(|doc| doc.review_attempt(target, nonce))
    }
}
