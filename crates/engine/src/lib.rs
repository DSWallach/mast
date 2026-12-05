//! mast-engine — the headless backend: sessions engine, doc host + command executor,
//! run journal + crash recovery, and the IPC RPC server.
//!
//! Spec: ARCHITECTURE.md §5 and docs/internal/research/feature-inventory.md §3. M2 surface:
//! sessions + docs + commands + minimal IPC. Terminals, repos/diffs, uploads, auth,
//! agent accounts, and the device-room host land in later milestones.

use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use async_trait::async_trait;
pub use mast_proto::{EngineInfo, HarnessId, WorkspaceScope};
use mast_rpc::{RpcError, RpcReply, RpcService, methods};

use mast_sync::DocsStore;

pub mod admin;
pub mod agent_accounts;
pub mod agent_tools;
pub mod analytics;
pub mod approval_commands;
pub mod archivable;
pub mod human_only;
pub mod coordination_tier;
/// The old name of [`coordination_tier`], kept for one release.
pub mod lead_role {
    pub use crate::coordination_tier::*;
}
pub mod path_leases;
pub mod peer_git;
pub mod peer_call;
pub mod peer_ledger;
pub mod peer_link;
pub mod peer_outbound;
pub mod perf_probe;
pub mod artifact_questions;
pub mod artifacts;
pub mod auth;
pub mod briefing;
pub mod briefing_feed;
pub mod briefing_outcome;
pub mod briefing_rollup;
pub mod briefing_sync;
mod call_nudge;
pub mod change_requests;
pub mod chat2_host;
mod chat_links;
mod chat_persistence;
pub mod chat_reports;
pub mod build_jobs;
pub mod chat_workspace_plan;
pub mod context_profile;
pub mod context_slice;
pub mod context_usage;
pub mod diff_sync;
pub mod directives;
pub mod provenance;
pub mod diff_targets;
pub mod doc_host;
pub mod driver_hooks;
pub mod execution_scope;
pub mod external_import;
pub mod friction_import;
pub mod git_gate;
mod github_batch;
mod http_error;
pub mod instance_lock;
mod approval_proposals;
mod failover_tier;
mod handoff_role_file;
mod handoff_roles;
pub mod instruction_delivery;
pub mod instruction_registry;
pub mod linear;
pub mod liveness;
pub mod living_docs;
pub mod local_import;
pub mod managed_accounts;
pub mod merge_queue;
pub mod manager_controls;
pub mod manager_status;
pub mod model_fit;
pub mod pricing;
pub(crate) mod model_defaults;
mod model_catalogs;
pub mod orchestrator_wakes;
mod automatic_manager_handoff;
mod coordinator_handoff;
mod credit_fallback;
mod worker_swap;
mod stale_needs_you;
pub mod quota_admission;
pub mod quota_broker;
pub mod quota_costs;
pub mod quota_probes;
mod quota_override;
pub mod quota_settings;
pub mod space_manager;
pub mod permission_rules;
pub mod personal_assistant;
pub mod mast_manager_authority;
pub mod pr_chat_links;
pub mod pr_dash;
mod external_runs;
mod pr_merged_wakes;
pub mod pr_review_launch;
pub mod pr_review_sync;
pub mod pr_ticket_cache;
pub mod profile;
pub mod project_actions;
pub mod project_document_inventory;
pub mod project_resync;
pub mod registry;
pub mod repos;
pub mod repository_discovery;
pub mod review_dispatch;
pub mod spec_loop_driver;
pub mod spec_audit;
pub mod spec_orchestrator;
pub mod spec_project;
pub mod spec_world;
pub mod review_sidecar;
pub mod rpc;
pub mod run_journal;
pub mod scheduled_tasks;
pub mod sessions;
pub mod side_chat;
pub mod source_control;
pub mod spaces;
pub mod subagent_scan;
pub mod subagent_transcript;
pub mod swr;
pub mod task_checkpoint;
pub mod terminals;
pub mod titles;
pub mod token_usage;
pub mod tool_watch;
mod transcript_history;
pub mod typesafe;
pub mod uploads;
mod watch_budget;
pub mod work_outline;
pub mod work_outline_health;
pub mod work_outline_launch;
pub mod work_outline_pr_links;
pub mod work_queue;
pub mod workflow_pack;
pub mod workflow_pack_service;
pub mod workspace_content_search;
pub mod workspace_files;
pub mod workspace_host;

#[cfg(test)]
mod send_now_revival_race_tests;

pub use agent_accounts::{AgentAccounts, AgentAccountsConfig, PromotableSlot};
pub use auth::{Auth, AuthConfig, AuthState, AuthUser, OrgMembership};
pub use change_requests::{ChangeRequestCacheKey, CheckoutChangeRequests};
pub use diff_sync::{
    CheckoutDiffSync, DiffFileTextPair, DiffSidecar, DiffSnapshot, TurnSnapshot,
    capture_commit_diff, capture_diff, capture_diff_against, capture_turn_diff, merge_base,
    read_diff_file_text, snapshot_tree, working_diff_base,
};
pub use doc_host::{ChatDocHandle, DocHost, DocHostConfig, EdgeConfig};
pub use instance_lock::InstanceLock;
pub use managed_accounts::{
    HomeCredentialStore, ManagedAccounts, ManagedAccountsConfig, claude_keychain_service,
};
pub use profile::EngineProfile;
pub use project_actions::ProjectActionsStore;
pub use registry::{HarnessDescriptor, HarnessRegistry, default_registry};
pub use repos::{CheckoutIdentity, Repos, worktree_branch_from_title};
pub use rpc::EngineRpc;
pub use run_journal::{JournalError, RunJournal};
pub use sessions::{JournaledEvent, SessionsEngine, SteerOutcome};
pub use source_control::{
    BranchHeadContext, ChangeRequestError, ChangeRequestProvider, ChangeRequestResolution,
    ChangeRequestResolver, CheckoutChangeRequestLookup, CheckoutSourceContext, GitHubCli,
    GitRemote, parse_git_remote,
};
pub use spaces::SpacesSync;
pub use terminals::Terminals;
pub use titles::TitleGenerator;
pub use uploads::{AttachmentChunk, Uploads};
pub use workspace_files::WorkspaceFiles;
pub use workspace_host::{
    DEFAULT_ORG_ID, DEFAULT_USER_ID, WORKSPACE_DOC_ID, WorkspaceHost, WorkspaceHostConfig,
};

pub(crate) const LEGACY_UNKNOWN_DEVICE_NAME: &str = "unknown-device";

#[derive(Debug, thiserror::Error)]
pub enum EngineError {
    #[error(transparent)]
    Token(#[from] mast_rpc::TokenError),
    #[error("doc: {0}")]
    Doc(#[from] mast_doc::DocError),
    #[error("journal: {0}")]
    Journal(#[from] run_journal::JournalError),
    #[error("store: {0}")]
    Store(#[from] mast_sync::StoreError),
    #[error("harness: {0}")]
    Harness(#[from] mast_harness::HarnessError),
    #[error("io: {0}")]
    Io(#[from] std::io::Error),
    #[error("{0}")]
    Other(String),
    #[error("a worker swap is starting a successor")]
    WorkerSwapInProgress,
    /// A queued row reached a chat the user archived after its drain checked:
    /// the row goes back to the head of the queue and waits for an un-archive.
    #[error("this chat is archived; its queued messages wait until it is restored")]
    ArchivedHold,
    #[error("{0}")]
    QuotaHeld(String),
    #[error("Waiting for the active provider turn to finish")]
    ProviderTurnBusy,
    #[error("This provider submission has already been claimed")]
    QuotaAlreadyClaimed,
    /// The submission's attempt id belongs to another operation or chat. The
    /// command is refused, never treated as a claimed replay.
    #[error("This provider submission does not match the operation or chat it was recorded for")]
    QuotaMismatch,
    /// A typed Work Outline instruction-delivery refusal. Its display is the
    /// wire form (`instruction-delivery/{json}`), so RPC failures carry the
    /// typed outcome; command resolutions use `message` and store the
    /// outcome on the command row.
    #[error(transparent)]
    InstructionDelivery(Box<mast_proto::InstructionDeliveryRejection>),
}

/// Epoch millis now — the doc/journal timestamp base.
pub(crate) fn now_ms() -> i64 {
    chrono::Utc::now().timestamp_millis()
}

/// Build completion wakes go through the chat's event queue.
struct BuildWake(doc_host::DocHost);

impl build_jobs::WakeSink for BuildWake {
    fn deliver(&self, chat_id: &str, text: &str, message_id: &str) -> Result<(), String> {
        self.0
            .queue_event_message(chat_id, text, message_id)
            .map(|_| ())
            .map_err(|e| e.to_string())
    }
}

pub(crate) fn new_id() -> String {
    uuid::Uuid::new_v4().to_string()
}

#[derive(Debug, Clone)]
pub struct EngineConfig {
    /// Data directory (default `~/.mast`, dev `~/.mast-dev`).
    pub data_dir: PathBuf,
    /// Edge base URL. An empty value selects local-only mode.
    pub edge_url: String,
    /// Explicit development bearer for edge room joins. Synced WorkOS runtimes
    /// obtain their bearer from [`Auth`]; development stays offline when this is absent.
    pub edge_token: Option<String>,
    /// Localhost IPC port for the UI.
    pub ipc_port: u16,
    /// Harness for doc-command runs on chats without a workspace `config` row.
    pub default_harness: HarnessId,
    /// Workspace-doc org (`ws/{orgId}` room). `None` = `$MAST_ORG_ID` or the dev default.
    /// In WorkOS mode the signed-in session's org wins.
    pub org_id: Option<String>,
    /// WorkOS client id. With an Edge URL, omitting it selects development mode.
    pub workos_client_id: Option<String>,
}

/// The assembled engine core — also constructible without the IPC server for tests
/// and the in-process (headed) mode.
pub struct EngineCore {
    pub scheduled_tasks: scheduled_tasks::ScheduledTasks,
    pub sessions: SessionsEngine,
    pub doc_host: DocHost,
    pub workspace: WorkspaceHost,
    pub registry: Arc<HarnessRegistry>,
    pub repos: Repos,
    pub workspace_files: WorkspaceFiles,
    pub terminals: Terminals,
    pub project_actions: ProjectActionsStore,
    pub project_document_inventory_gate: Arc<std::sync::Mutex<()>>,
    pub previews: mast_preview::PreviewService,
    pub change_requests: CheckoutChangeRequests,
    pub diff_sync: CheckoutDiffSync,
    /// Per-chat diff targets (`bind_chat_worktree`, the Changes pane picker);
    /// the same instance diff-sync and `EngineRpc` use.
    pub diff_targets: diff_targets::DiffTargets,
    pub spaces_sync: SpacesSync,
    pub uploads: Uploads,
    pub agent_accounts: AgentAccounts,
    /// Per-project managed accounts (homes under the data dir).
    pub managed_accounts: ManagedAccounts,
    pub device_id: String,
    /// Local→synced profile import (account-scoped runtimes only).
    pub local_import: Option<local_import::LocalImporter>,
    /// Import of a Claude Code session Mast didn't launch itself (any
    /// profile scope — unlike `local_import`, not account-scoped).
    pub external_import: external_import::ExternalSessionImporter,
    /// Read-only codespace poller for external runs (device-local state).
    pub external_runs: external_runs::ExternalRuns,
    /// PR/ticket linkage cache for the multi-chat overview (ticket 002 phase
    /// 2) — a pure cache read; its background sweep is spawned once here and
    /// runs until shutdown.
    pub pr_ticket_cache: pr_ticket_cache::PrTicketCache,
    /// Linear integration (key, client, caches); its linked-item sync loop
    /// is spawned once here. Tests `reconfigure` it onto a mock endpoint.
    pub linear: linear::LinearService,
    /// PR review sync (Work Outline items for review requests); its loop is
    /// spawned once here. Tests `reconfigure` it onto a fake `gh`.
    pub pr_review_sync: pr_review_sync::PrReviewSyncService,
    /// Per-chat context-window usage percent for the overview's tile sizing
    /// (session-canvas parity) — a live-doc read backed by a transcript-tail
    /// fallback, both bounded/cheap; no background sweep needed (see
    /// `context_usage`'s module doc comment).
    pub context_usage: context_usage::ContextUsageProvider,
    /// Planning artifacts (registry rows, profile-store snapshots, the
    /// stored-file watcher, render-check routing). Shared by every RPC
    /// surface so the UI's render registration reaches agent tool calls.
    pub artifacts: artifacts::ArtifactsService,
    /// The spec loop driver; it only runs after a Manager's explicit `spec_loop` start.
    pub spec_loop: Option<std::sync::Arc<spec_loop_driver::SpecLoopDriver>>,
    /// The engine's one build queue, or why it has none; every RPC surface shares it.
    build_queue: Result<build_jobs::BuildJobs, build_jobs::startup::Unavailable>,
    build_queue_task: std::sync::Mutex<Option<tokio::task::JoinHandle<()>>>,
    /// The engine's one merge queue, with the living-docs land hook installed;
    /// absent while there is no build queue or documentation ledger.
    merge_queue: Option<merge_queue::MergeQueue>,
    pub orchestrator_wakes: orchestrator_wakes::OrchestratorWakes,
    /// Shared launch and handoff serialization for every engine RPC surface.
    pub(crate) work_item_launch: work_outline_launch::WorkItemLaunchService,
    pub review_dispatch: review_dispatch::ReviewDispatcher,
    automatic_manager_handoff: tokio_util::sync::CancellationToken,
    credit_fallback: tokio_util::sync::CancellationToken,
    /// Owns the context-swap hook. The sessions engine holds it only weakly:
    /// the hook holds the sessions engine, and a strong hold back would keep
    /// the whole engine graph alive after shutdown.
    _context_swap: Option<Arc<dyn context_usage::swap::ContextSwapHook>>,
    work_queue_cancel: tokio_util::sync::CancellationToken,
    /// Ends the loop that collects worker reports from saved paired devices.
    peer_outbound_cancel: tokio_util::sync::CancellationToken,
    workspace_scope: WorkspaceScope,
    /// Host-local workflow pack import receipts.
    workflow_pack_receipts: PathBuf,
    /// Auth service (attached by [`Engine::run`]; a lazy dev-mode instance otherwise).
    auth: std::sync::Mutex<Option<Auth>>,
    /// Peer link cache for `targetDeviceId` routing (attached when edge+auth are ready).
    links: std::sync::Mutex<Option<Arc<mast_rpc::LinkCache>>>,
    /// Release checker (attached by [`Engine::assemble_runtime`]) — the
    /// UpdateStatus stream + ApplyUpdate.
    updater: std::sync::Mutex<Option<mast_update::Updater>>,
    /// The updater's token-change wake forwarder — owned so shutdown can end it.
    updater_wake: std::sync::Mutex<Option<tokio::task::JoinHandle<()>>>,
    /// The PR/ticket sweep — owned so shutdown can end it. It reaches the
    /// doc host through the merged-PR wakes.
    pr_ticket_sweep: std::sync::Mutex<Option<tokio::task::JoinHandle<()>>>,
    token_usage_retention: std::sync::Mutex<Option<tokio::task::JoinHandle<()>>>,
    /// Exclusive data-dir lock — held for the engine's lifetime (single-instance).
    _instance_lock: InstanceLock,
}

impl EngineCore {
    /// Hold launch serialization for deterministic integration tests.
    #[cfg(debug_assertions)]
    #[doc(hidden)]
    pub async fn test_work_item_launch_guard(&self) -> tokio::sync::MutexGuard<'_, ()> {
        self.work_item_launch.test_gate().await
    }
    /// Skip the provider quota gate, for fake harnesses that have no provider to read.
    #[cfg(debug_assertions)]
    #[doc(hidden)]
    pub fn test_disable_quota_gate(&self) {
        self.sessions.test_disable_quota();
        self.work_item_launch.test_disable_quota();
    }
    /// Skip only the launch-time quota check and turn the per-turn gate back on (the
    /// test isolation env switches it off), so turns read the offline fixture.
    #[cfg(debug_assertions)]
    #[doc(hidden)]
    pub fn test_disable_launch_quota_gate(&self) {
        self.sessions.test_enable_quota();
        self.work_item_launch.test_disable_quota();
    }
    #[cfg(debug_assertions)]
    #[doc(hidden)]
    pub fn test_inject_work_item_launch_fault(&self, step: work_outline_launch::LaunchStep) {
        self.work_item_launch.inject_fault(Some(step));
    }

    /// Replace the automatic watcher with one paused after registration.
    #[cfg(debug_assertions)]
    #[doc(hidden)]
    pub fn test_start_paused_manager_watcher(&self) -> (tokio_util::sync::CancellationToken, tokio::sync::oneshot::Sender<()>) {
        self.automatic_manager_handoff.cancel();
        automatic_manager_handoff::start_paused(self.workspace.clone(), self.doc_host.clone(), self.sessions.clone(), self.artifacts.clone(), self.orchestrator_wakes.clone(), self.work_item_launch.clone())
    }
    #[cfg(debug_assertions)]
    #[doc(hidden)]
    pub fn test_start_timer_paused_manager_watcher(&self) -> (tokio_util::sync::CancellationToken, tokio::sync::oneshot::Receiver<()>, tokio::sync::oneshot::Sender<()>) {
        self.automatic_manager_handoff.cancel();
        automatic_manager_handoff::start_with_timer_paused(self.workspace.clone(), self.doc_host.clone(), self.sessions.clone(), self.artifacts.clone(), self.orchestrator_wakes.clone(), self.work_item_launch.clone())
    }
    /// Open stores under `data_dir`, wire sessions ⇄ doc host ⇄ workspace host, and
    /// recover stale journals from a previous crash. Identity comes from
    /// `$MAST_ORG_ID` / `$MAST_USER_ID` (dev defaults `dev-org` / `dev-user`);
    /// use [`Self::assemble_with_identity`] to pass one explicitly.
    pub fn assemble(
        data_dir: &Path,
        registry: Arc<HarnessRegistry>,
        default_harness: HarnessId,
        edge: Option<EdgeConfig>,
    ) -> Result<Self, EngineError> {
        let org_id = env_or("MAST_ORG_ID", DEFAULT_ORG_ID);
        let user_id = env_or("MAST_USER_ID", DEFAULT_USER_ID);
        let profile = EngineProfile::development(data_dir, &org_id, &user_id);
        Self::assemble_with_profile(profile, registry, default_harness, edge)
    }

    pub fn assemble_with_identity(
        data_dir: &Path,
        registry: Arc<HarnessRegistry>,
        default_harness: HarnessId,
        edge: Option<EdgeConfig>,
        org_id: &str,
        user_id: &str,
    ) -> Result<Self, EngineError> {
        let profile = EngineProfile::synced(data_dir, org_id, user_id);
        Self::assemble_with_profile(profile, registry, default_harness, edge)
    }

    /// Assemble the engine against one resolved, immutable workspace profile.
    pub fn assemble_with_profile(
        profile: EngineProfile,
        registry: Arc<HarnessRegistry>,
        default_harness: HarnessId,
        edge: Option<EdgeConfig>,
    ) -> Result<Self, EngineError> {
        let data_dir = profile.device_root();
        mast_proto::env::assert_test_home_isolated(data_dir);
        mast_proto::env::assert_test_home_isolated(profile.store_root());
        std::fs::create_dir_all(data_dir)?;
        // Single-instance guard: two engines on one data dir would race the
        // SQLite snapshots + journals. Taken before any store opens or the IPC
        // port binds; held (and kernel-released on crash) for the engine's life.
        let lock = InstanceLock::acquire(data_dir)?;
        Self::assemble_with_profile_locked(profile, registry, default_harness, edge, lock)
    }

    /// Assemble against a pre-acquired [`InstanceLock`]. The headed app takes
    /// the lock before binding the IPC port so the listener owner and the
    /// data-dir owner cannot diverge when several viewports bootstrap at once.
    pub fn assemble_with_profile_locked(
        profile: EngineProfile,
        registry: Arc<HarnessRegistry>,
        default_harness: HarnessId,
        edge: Option<EdgeConfig>,
        lock: InstanceLock,
    ) -> Result<Self, EngineError> {
        Self::assemble_locked(profile, registry, default_harness, edge, lock, None)
    }

    /// [`Self::assemble`] with explicit agent-account dirs, so a test never
    /// reads or links the real default logins.
    #[cfg(test)]
    pub(crate) fn assemble_with_accounts(
        data_dir: &Path,
        registry: Arc<HarnessRegistry>,
        default_harness: HarnessId,
        edge: Option<EdgeConfig>,
        accounts: AgentAccountsConfig,
    ) -> Result<Self, EngineError> {
        let org_id = env_or("MAST_ORG_ID", DEFAULT_ORG_ID);
        let user_id = env_or("MAST_USER_ID", DEFAULT_USER_ID);
        let profile = EngineProfile::development(data_dir, &org_id, &user_id);
        mast_proto::env::assert_test_home_isolated(data_dir);
        std::fs::create_dir_all(data_dir)?;
        let lock = InstanceLock::acquire(data_dir)?;
        Self::assemble_locked(profile, registry, default_harness, edge, lock, Some(accounts))
    }

    /// `accounts` overrides the environment-resolved default logins.
    fn assemble_locked(
        profile: EngineProfile,
        registry: Arc<HarnessRegistry>,
        default_harness: HarnessId,
        edge: Option<EdgeConfig>,
        lock: InstanceLock,
        accounts: Option<AgentAccountsConfig>,
    ) -> Result<Self, EngineError> {
        let data_dir = profile.device_root();
        mast_proto::env::assert_test_home_isolated(data_dir);
        mast_proto::env::assert_test_home_isolated(profile.store_root());
        std::fs::create_dir_all(data_dir)?;
        let legacy_uploads_root = profile.claim_legacy_uploads_root()?;
        let device_id = load_or_create_device_id(data_dir)?;
        // This device's harness enablement (Settings → Agents) rides the
        // engine data dir — per-device, like the CLI installs it gates.
        registry.load_prefs(data_dir);
        // Runtime model catalog (`models.json`), re-read on each catalog read.
        mast_harness::model_config::install(data_dir);
        #[cfg(feature = "startup-bench")]
        let store_started = std::time::Instant::now();
        let store = Arc::new(DocsStore::open(profile.store_root())?);
        #[cfg(feature = "startup-bench")]
        eprintln!(
            "BENCH phase | registry_store_open | ms={:.3}",
            store_started.elapsed().as_secs_f64() * 1000.0
        );
        let store_for_import = store.clone();
        let journal = Arc::new(RunJournal::open(profile.store_root().join("journals"))?);
        let sessions = SessionsEngine::new(device_id.clone(), journal, registry.clone());
        match token_usage::TokenUsage::open(profile.store_root()) {
            Ok(usage)=>sessions.set_token_usage(usage),
            Err(error)=>tracing::error!(%error,"token usage recording unavailable"),
        }
        sessions.set_auto_capture_friction(registry.friction_settings().auto_capture);
        let doc_host = DocHost::new(
            store.clone(),
            DocHostConfig {
                device_id: device_id.clone(),
                default_harness,
                edge: edge.clone(),
            },
        );
        let workspace = WorkspaceHost::open_with_approval_history(
            store,
            WorkspaceHostConfig {
                device_id: device_id.clone(),
                device_name: local_device_name(&device_id),
                platform: std::env::consts::OS.to_string(),
                org_id: profile.org_id().to_string(),
                user_id: profile.user_id().to_string(),
                edge: edge.clone(),
            },
            profile.scope() != WorkspaceScope::Synced,
        )?;
        let token_usage_retention=sessions.token_usage().map(|usage|usage.follow_deletions(workspace.clone()));
        doc_host.set_workspace(workspace.clone());
        // Workers a coordinator hand-off left under an archived predecessor
        // report to its live successor from here on. Idempotent.
        let repaired = workspace.repair_stale_parent_chats();
        if !repaired.is_empty() {
            tracing::info!(chats = ?repaired, "moved chats off archived hand-off predecessors");
        }
        doc_host.set_instruction_registry(Arc::new(workspace.clone()));
        // Everything the dispatch gate needs (workspace + repos, so
        // `execution_scope()` exists) is wired BEFORE sessions: wiring
        // sessions kicks queue drains, and `recover_stale` spawns auto-resume
        // dispatches. Without repos, a bound Chat's auto-resume was rejected
        // as configInvalid and its resume attempt consumed.
        let repos = Repos::new(data_dir, &device_id);
        doc_host.set_repos(repos.clone());
        let work_item_launch = work_outline_launch::WorkItemLaunchService::new(
            workspace.clone(), doc_host.clone(), sessions.clone(),
            doc_host.execution_scope().expect("repos wired").clone(),
        );
        let agent_accounts_config =
            accounts.unwrap_or_else(|| AgentAccountsConfig::detect(data_dir));
        let managed_accounts = ManagedAccounts::new(ManagedAccountsConfig::new(
            data_dir,
            agent_accounts_config.claude_config_dir.clone(),
            agent_accounts_config.codex_home.clone(),
        ));
        sessions.set_managed_accounts(managed_accounts.clone());
        let agent_accounts = AgentAccounts::new(agent_accounts_config.clone());
        quota_probes::wire_launch_quota(
            &quota_probes::QuotaService::shared(&workspace.store_root()),
            &work_item_launch,
            &agent_accounts,
            &sessions,
            &doc_host,
            &workspace,
        );
        let orchestrator_wakes = orchestrator_wakes::OrchestratorWakes::new(
            sessions.clone(),
            doc_host.clone(),
            workspace.clone(),
            Some(data_dir.join("orchestrator-wakes.json")),
            orchestrator_wakes::system_clock(),
        );
        let model_fit = model_fit::ModelFitLedger::open(profile.store_root())
            .inspect_err(|error| tracing::warn!(%error, "model-fit recording unavailable"))
            .ok();
        if let Some(ledger) = &model_fit {
            orchestrator_wakes.set_model_fit(ledger.clone());
            let prices = pricing::shared(&data_dir.join("pricing"));
            ledger.set_price_store(prices.clone());
            if !mast_harness::soak::enabled() {
                pricing::start_background_sync(prices);
            }
        }
        // Load device-local grants before wiring sessions: wiring starts queue
        // drains, and a recovered Assistant turn must see its designation.
        sessions.agent_tokens().admin().set_store(data_dir.join("admin-grants.json"));
        sessions.agent_tokens().personal_assistant().set_store(data_dir.join("personal-assistant.json"));
        sessions.agent_tokens().personal_assistant().reconcile_start(&workspace);
        sessions.agent_tokens().pending_handoffs.open(data_dir.join("pending-role-handoffs.json"))?;
        workspace.open_approval_proposals(data_dir.join("approval-proposals.json"));
        doc_host.set_sessions(sessions.clone());
        sessions.set_doc_host(doc_host.clone());
        // Before recovery, so a side chat interrupted by the restart is
        // retired instead of revived.
        match doc_host.archive_orphaned_side_chats() {
            0 => {}
            archived => tracing::info!(archived, "archived side chats left without a pane"),
        }
        doc_host.spawn_side_chat_reaper();
        doc_host.quota_waker()(None);
        let soak = mast_harness::soak::enabled();
        match if soak {
            Ok(0)
        } else {
            sessions.recover_stale()
        } {
            Ok(0) => {}
            Ok(recovered) => tracing::info!(recovered, "stale sessions recovered on boot"),
            Err(err) => tracing::error!(error = %err, "stale-session recovery failed"),
        }
        doc_host.spawn_transcript_salvage(profile.store_root().join("journals"));
        let change_requests = CheckoutChangeRequests::start(repos.clone(), &device_id);
        let workspace_files =
            WorkspaceFiles::new(repos.clone(), workspace.clone(), device_id.clone());
        let terminals = Terminals::new();
        let project_actions = ProjectActionsStore::open(profile.store_root())?;
        let project_document_inventory_gate = Arc::new(std::sync::Mutex::new(()));
        doc_host.set_project_action_runtime(project_actions.clone(), terminals.clone());
        let previews = mast_preview::PreviewService::new(
            profile.store_root().join("previews.json"),
            device_id.clone(),
            local_device_name(&device_id),
        )
        .map_err(|e| EngineError::Other(e.to_string()))?;
        let uploads = Uploads::from_root_with_fallback(
            profile.uploads_root(),
            legacy_uploads_root.as_deref(),
        );
        // A recorded local→synced import grants this account the local
        // profile's uploads root read-only — transcripts imported earlier
        // embed absolute paths under it (same shape as the legacy adoption).
        if profile.scope() != WorkspaceScope::Local
            && let Some(root) =
                local_import::marker_grants_read_root(data_dir, profile.org_id(), profile.user_id())
        {
            uploads.add_read_only_root(&root);
        }
        // Queued-attachment support: the doc host resolves `pending://` refs
        // against this store and pushes staged bytes to remote hosts.
        doc_host.set_uploads(uploads.clone());
        sessions.set_generated_images(
            uploads.clone(),
            agent_accounts_config.codex_home.join("generated_images"),
        );
        let local_import = (profile.scope() == WorkspaceScope::Synced).then(|| {
            local_import::LocalImporter::new(
                data_dir,
                &device_id,
                profile.org_id(),
                profile.user_id(),
                store_for_import.clone(),
                profile.store_root().join("journals"),
                workspace.clone(),
                uploads.clone(),
            )
        });
        let scheduled_tasks = scheduled_tasks::ScheduledTasks::open(profile.store_root(), profile.device_root(), workspace.clone(), doc_host.clone(), sessions.clone(), registry.clone(), work_item_launch.clone(), orchestrator_wakes.clone())?;
        let external_import = external_import::ExternalSessionImporter::new(
            store_for_import.clone(),
            &device_id,
            workspace.clone(),
            scheduled_tasks.clone(),
        );
        // Includes one-shot repair and stale-sync jobs, not just auto-adopt.
        let external_import_enabled = external_import.enabled();
        // One-time, idempotent repair for chats imported before `last_message_at`
        // stamping existed (see `repair_missing_timestamps`'s doc comment) —
        // off the boot path since it's a blocking doc-store walk.
        if external_import_enabled {
            let importer = external_import.clone();
            tokio::task::spawn_blocking(move || match importer.repair_missing_timestamps() {
                Ok(0) => {}
                Ok(n) => tracing::info!(
                    count = n,
                    "repaired missing last_message_at on imported chats"
                ),
                Err(err) => tracing::warn!(error = %err, "last_message_at repair pass failed"),
            });
        }
        // Same reasoning again, for chats imported before `scan()`/
        // `bulk_import_from_session_canvas` learned to filter out
        // classifier/title-gen throwaway transcripts (see
        // `repair_junk_imports`'s doc comment) — hard-deletes the junk chats
        // a bulk import from before this fix left behind. Also purges chats
        // adopted from Mast's own title-generator runs (first message =
        // `TITLE_INSTRUCTIONS`; see `MAST_TITLE_PROMPT_PREFIX`), since the
        // pass keys off `is_synthetic_prompt`.
        if external_import_enabled {
            let importer = external_import.clone();
            tokio::task::spawn_blocking(move || match importer.repair_junk_imports() {
                Ok(0) => {}
                Ok(n) => tracing::info!(
                    count = n,
                    "removed junk classifier/title-gen chats imported before this fix"
                ),
                Err(err) => tracing::warn!(error = %err, "junk-import repair pass failed"),
            });
        }
        // Same reasoning again, for chats imported before `import()` learned
        // to stamp a Claude Code `ChatConfig` (see `repair_missing_config`'s
        // doc comment) — without it, resuming one of these chats can dispatch
        // on the wrong harness.
        if external_import_enabled {
            let importer = external_import.clone();
            tokio::task::spawn_blocking(move || match importer.repair_missing_config() {
                Ok(0) => {}
                Ok(n) => tracing::info!(
                    count = n,
                    "backfilled missing Claude Code config on imported chats"
                ),
                Err(err) => tracing::warn!(error = %err, "config repair pass failed"),
            });
        }
        // Shares the same store `external_import`/`doc_host` use — the live
        // path is a bare snapshot peek, same store instance every chat doc
        // is already persisted to. Built here (rather than after the repair
        // block below, as it used to be) because `repair_missing_titles` now
        // needs its two-source transcript resolution too.
        let context_usage = context_usage::ContextUsageProvider::new(store_for_import.clone());
        // Same reasoning again, for chats imported before `import()` learned
        // the priority-chain title resolution (agent-mode task-name registry
        // > ai-title > first real user message — see `repair_missing_titles`'s
        // doc comment): without it, a chat with no `ai-title` record landed
        // with `title: None`, rendered "New session" by every UI surface.
        // Also covers chats with no import cursor at all but a recorded
        // harness session (e.g. one Mast itself launched) — same
        // cursor-or-harness-session transcript resolution `repair_missing_links`
        // uses, via `context_usage`.
        if external_import_enabled {
            let importer = external_import.clone();
            let context_usage = context_usage.clone();
            tokio::task::spawn_blocking(move || {
                match importer.repair_missing_titles(&context_usage) {
                    Ok(0) => {}
                    Ok(n) => tracing::info!(count = n, "resolved missing titles on imported chats"),
                    Err(err) => tracing::warn!(error = %err, "title repair pass failed"),
                }
            });
        }
        if external_import_enabled {
            let importer = external_import.clone();
            tokio::task::spawn_blocking(move || {
                match importer.repair_scheduled_tasks() {
                    Ok(0) => {}
                    Ok(n) => tracing::info!(count = n, "tagged imported scheduled-task runs"),
                    Err(err) => tracing::warn!(error = %err, "scheduled-task repair pass failed"),
                }
                match importer.backfill_scheduled_source_files() {
                    Ok(0) => {}
                    Ok(n) => tracing::info!(count = n, "recorded source files of imported runs"),
                    Err(err) => tracing::warn!(error = %err, "scheduled-run source backfill failed"),
                }
            });
        }
        // Chats that ran before `Chat.actual_model` existed: recover the model
        // the harness reported from the run journal (read-only on the journal).
        {
            let sessions = sessions.clone();
            tokio::task::spawn_blocking(move || match sessions.backfill_actual_models() {
                0 => {}
                n => tracing::info!(count = n, "backfilled actual model from run journals"),
            });
        }
        let pr_review_sync = pr_review_sync::PrReviewSyncService::new(
            workspace.clone(),
            repos.clone(),
            pr_review_sync::PrReviewSyncConfig::default(),
        );
        // Work item PR links re-read stored transcripts once (backfill).
        pr_review_sync.set_transcript_reader(work_outline_pr_links::store_transcript_reader(
            store_for_import.clone(),
        ));
        let linear = linear::LinearService::default();
        #[cfg(feature = "startup-bench")]
        let cache_started = std::time::Instant::now();
        linear.set_cache_dir(&data_dir.join("cache"));
        if linear.set_account_catalog_path(&data_dir.join("linear-accounts.json")).is_err() {
            tracing::warn!("linear: could not load account labels");
        }
        #[cfg(feature = "startup-bench")]
        eprintln!(
            "BENCH phase | linear_cache_setup | ms={:.3}",
            cache_started.elapsed().as_secs_f64() * 1000.0
        );
        if !soak {
            linear::sync::spawn_sync_loop(
                linear.clone(),
                workspace.clone(),
                Some(pr_review_sync.clone()),
            );
        }
        let pr_ticket_cache = pr_ticket_cache::PrTicketCache::new();
        #[cfg(feature = "ui-driver")]
        let driver_pr_count = match std::fs::read_to_string(data_dir.join("driver-pr-count")) {
            Ok(count) => Some(count),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => None,
            Err(error) => return Err(error.into()),
        };
        #[cfg(feature = "ui-driver")]
        if let Some(count) = driver_pr_count {
            // This feature is test-only. Fail closed before invoking the stub:
            // require the driver's guarded scratch root and a kernel network denial.
            let root = std::env::var_os("MAST_DRIVER_ROOT")
                .ok_or_else(|| EngineError::Other("missing driver scratch root".into()))?;
            let root = std::path::PathBuf::from(root).canonicalize()?;
            let data = data_dir.canonicalize()?;
            let shim = std::env::var_os("MAST_SOAK_SHIM_DIR")
                .ok_or_else(|| EngineError::Other("missing driver shim directory".into()))?;
            let shim = std::path::PathBuf::from(shim).canonicalize()?;
            if !soak || external_import_enabled || !data.starts_with(&root)
                || shim != root.join("shims") || mast_harness::soak::driver_preflight().is_err() {
                return Err(EngineError::Other(
                    "driver PR fixtures require the isolated driver sandbox".into(),
                ));
            }
            let count = count.trim().parse()
                .map_err(|_| EngineError::Other("invalid driver PR fixture count".into()))?;
            pr_ticket_cache.load_driver_fixtures(count).map_err(EngineError::Other)?;
        }
        pr_ticket_cache.set_linear(linear.clone(), workspace.clone());
        if !soak {
            pr_review_sync.spawn_sync_loop();
        }
        // Same reasoning as the four repairs above (ticket 0xx design item
        // 6): backfill durable PR/ticket links for chats whose transcript
        // predates the feature — off the boot path, needs `context_usage`'s
        // two-source transcript resolution so it's built after that.
        if external_import_enabled {
            let importer = external_import.clone();
            let context_usage = context_usage.clone();
            tokio::task::spawn_blocking(move || {
                match importer.repair_missing_links(&context_usage) {
                    Ok(0) => {}
                    Ok(n) => tracing::info!(
                        count = n,
                        "backfilled missing PR/ticket links on imported chats"
                    ),
                    Err(err) => tracing::warn!(error = %err, "PR/ticket link repair pass failed"),
                }
            });
        }
        // Keep imported chats current with their (possibly still-growing)
        // source transcripts: stat-only staleness check per chat, real sync
        // only for changed files (see `sync_stale_imports`).
        {
            let importer = external_import.clone();
            let completed_tail_recovery = sessions.clone();
            tokio::spawn(async move {
                if external_import_enabled {
                    let sync =
                        tokio::task::spawn_blocking(move || importer.sync_stale_imports()).await;
                    match sync {
                        Ok(Ok((0, _))) => {}
                        Ok(Ok((n, m))) => {
                            tracing::info!(count = n, new_messages = m, "synced stale imported chats")
                        }
                        Ok(Err(err)) => tracing::warn!(error = %err, "stale import sync pass failed"),
                        Err(err) => tracing::warn!(error = %err, "stale import sync pass panicked"),
                    }
                }
                // Imported EOF tails and native journal commits share the same
                // repair shape. Reconcile only after the stale-source pass so
                // the importer gets first chance to append its authoritative
                // assistant row and the journal fallback cannot race it.
                match tokio::task::spawn_blocking(move || {
                    completed_tail_recovery.recover_completed_tails()
                })
                .await
                {
                    Ok(Ok(0)) => {}
                    Ok(Ok(n)) => {
                        tracing::info!(count = n, "recovered completed assistant journal tails")
                    }
                    Ok(Err(err)) => tracing::warn!(error = %err, "completed-tail recovery failed"),
                    Err(err) => tracing::warn!(error = %err, "completed-tail recovery panicked"),
                }
            });
        }
        // Auto-adopt externally started sessions: once at boot (queued after
        // the stale-sync pass on the blocking pool) and then every 5 minutes
        // for the engine's lifetime. Kill switch: MAST_DISABLE_AUTO_ADOPT.
        // Skipped for the Development scope (test/dev harness profiles) so
        // synthetic-HOME tests aren't raced by a background adopter.
        if profile.scope() != WorkspaceScope::Development && !soak && external_import_enabled {
            let importer = external_import.clone();
            tokio::spawn(async move {
                let mut interval = tokio::time::interval(std::time::Duration::from_secs(5 * 60));
                loop {
                    interval.tick().await;
                    let importer = importer.clone();
                    let result = tokio::task::spawn_blocking(move || {
                        importer.auto_adopt_external_sessions()
                    })
                    .await;
                    match result {
                        Ok(Ok(0)) => {}
                        Ok(Ok(n)) => tracing::info!(count = n, "auto-adopted external sessions"),
                        Ok(Err(err)) => tracing::warn!(error = %err, "auto-adopt sweep failed"),
                        Err(err) => tracing::warn!(error = %err, "auto-adopt sweep panicked"),
                    }
                }
            });
        }
        context_usage.set_managed_accounts(managed_accounts.clone());
        let titles = TitleGenerator::new(workspace.clone(), registry.clone(), repos.clone());
        if let Some(usage) = sessions.token_usage() { titles.set_token_usage(usage); }
        titles.set_managed_accounts(managed_accounts.clone());
        sessions.set_titles(titles);
        let diff_sync = CheckoutDiffSync::start(repos.clone(), workspace.clone(), &device_id, edge);
        // One chat diff targets service: diff-sync reads its rows and follows
        // its changes; `EngineRpc` (via the shared `diff_sync`) serves the
        // picker RPCs through the same instance.
        let diff_targets =
            diff_targets::DiffTargets::new(repos.clone(), workspace.clone(), device_id.clone());
        diff_sync.set_diff_targets(diff_targets.clone());
        // The agent-tools service is built inside `EngineRpc::new`, which wires
        // it to this same instance from `diff_sync.diff_targets()`.
        // Turn starts snapshot the checkout tree — the "Latest turn" diff base.
        let turn_diff = diff_sync.clone();
        sessions.set_turn_listener(Arc::new(move |chat_id, cwd| {
            turn_diff.note_turn_start(chat_id, cwd);
        }));
        // Commit → chat provenance: record on HEAD moves of bound worktrees.
        {
            let transcripts = doc_host.clone();
            let reader: provenance::TranscriptReader =
                Arc::new(move |chat_id| transcripts.peek_entries(chat_id));
            workspace_files.set_transcript_reader(reader.clone());
            let recorder = provenance::ProvenanceRecorder::new(workspace.clone(), reader);
            let weak = Arc::downgrade(&recorder);
            diff_sync.set_head_move_listener(Arc::new(move |head_move| {
                if let Some(recorder) = weak.upgrade() {
                    recorder.handle_in_background(head_move);
                }
            }));
            let mut statuses = sessions.watch_sessions();
            let weak = Arc::downgrade(&recorder);
            tokio::spawn(async move {
                // The task owns the recorder; the listener's Weak ends with it.
                let recorder = recorder;
                loop {
                    {
                        let snapshot = statuses.borrow_and_update().clone();
                        recorder.observe_sessions(&snapshot, chrono::Utc::now().timestamp_millis());
                    }
                    if statuses.changed().await.is_err() {
                        break;
                    }
                }
                drop(weak);
            });
        }
        let spaces_sync = SpacesSync::start(repos.clone(), workspace.clone(), &device_id);
        let artifacts = artifacts::ArtifactsService::new(workspace.clone());
        {
            let artifacts = artifacts.clone();
            sessions.set_assistant_text_listener(Arc::new(move |chat_id, text| {
                artifacts.note_assistant_text(chat_id, text);
            }));
        }
        artifacts.spawn_backfill_run_stamps();
        artifacts.spawn_watch_loop();
        artifact_questions::ArtifactQuestionSync::new(artifacts.clone()).spawn_loop();
        handoff_roles::start_recovery(
            workspace.clone(),
            &doc_host,
            sessions.agent_tokens(),
            orchestrator_wakes.clone(),
            data_dir,
        )?;
        if !soak {
            orchestrator_wakes.spawn_watchers();
        }
        let automatic_manager_handoff = automatic_manager_handoff::start(
            workspace.clone(), doc_host.clone(), sessions.clone(), artifacts.clone(),
            orchestrator_wakes.clone(), work_item_launch.clone(),
        );
        let credit_fallback = if soak {
            tokio_util::sync::CancellationToken::new()
        } else {
            // One pass: chats whose work already moved on stop counting as
            // needing the user, and requests that outlived their chat clear.
            // Later changes arrive as events (a successor, an archive).
            let (reconcile_workspace, reconcile_sessions) = (workspace.clone(), sessions.clone());
            tokio::task::spawn_blocking(move || stale_needs_you::reconcile(&reconcile_workspace, &reconcile_sessions));
            // Fallback and the drain read the broker's last readings; without
            // a broker (nothing launched yet) everything is unknown, as before.
            let quota = Arc::new(quota_probes::QuotaView::new(quota_probes::QuotaService::shared(&workspace.store_root())));
            let cancel = credit_fallback::start_with_headroom(
                workspace.clone(), sessions.clone(), work_item_launch.clone(), orchestrator_wakes.clone(),
                doc_host.clone(), artifacts.clone(), quota.clone(),
            );
            worker_swap::start(
                credit_fallback::swapper(
                    workspace.clone(), sessions.clone(), work_item_launch.clone(), orchestrator_wakes.clone(),
                    doc_host.clone(), artifacts.clone(), quota.clone(),
                ),
                sessions.clone(), quota, cancel.child_token(),
            );
            cancel
        };
        let context_swap = (!soak).then(|| {
            let hook = context_usage::swap::live_hook(
                workspace.clone(), sessions.clone(), work_item_launch.clone(), orchestrator_wakes.clone(),
                context_usage::swap::ContextSwapPolicy::default(),
            );
            sessions.set_context_swap(&hook);
            hook
        });
        let review_dispatch = review_dispatch::ReviewDispatcher::new(
            workspace.clone(),
            work_item_launch.clone(),
            Some(data_dir.join("review-dispatches.json")),
        )
        .with_agent_accounts(agent_accounts.clone())
        .with_living_docs(sessions.agent_tokens().pending_handoffs.living_docs());
        let work_queue_cancel = tokio_util::sync::CancellationToken::new();
        let build_queue = build_jobs::startup::open(data_dir, Arc::new(BuildWake(doc_host.clone())));
        let review_dispatch = review_dispatch.with_approved_build_verdicts(build_queue.is_ok());
        match &build_queue {
            Ok(_) => {}
            Err(reason @ build_jobs::startup::Unavailable::Invalid(_)) => {
                tracing::warn!(%reason, "build queue is unavailable")
            }
            Err(reason) => tracing::debug!(%reason, "build queue is unavailable"),
        }
        // Recovery and scheduling reach the build host, so they run beside startup, never in it.
        let build_queue_task = build_queue.as_ref().ok().filter(|_| !soak).map(|jobs| {
            let workspace = workspace.clone();
            jobs.serve(move |jobs| agent_tools::apply_build_approvals(jobs, &workspace))
        });
        if let (Ok(jobs), false) = (&build_queue, soak) {
            // An archive that happened while the engine was down, or before its cancel ran.
            // Stopping a running job reaches the build host, so it runs on its own thread.
            let (jobs, workspace) = (jobs.clone(), workspace.clone());
            std::thread::spawn(move || {
                let cancelled = jobs.cancel_for_archived_owners(&|chat| workspace.archived_without_successor(chat));
                if cancelled > 0 {
                    tracing::info!(cancelled, "cancelled build jobs owned by archived chats");
                }
            });
        }
        workspace.set_doc_debt_gate(sessions.agent_tokens().pending_handoffs.living_docs());
        // Publishing the artifact a doc debt points at is the update that clears it.
        if let Some(ledger) = sessions.agent_tokens().pending_handoffs.living_docs() {
            artifacts.set_revision_published_hook(Some(Arc::new(move |artifact, hash| {
                if let Err(error) = ledger.on_artifact_revision(artifact, hash) {
                    tracing::warn!(%error, artifact, "doc debt was not cleared for a published artifact");
                }
            })));
        }
        let merge_queue = match (&build_queue, sessions.agent_tokens().pending_handoffs.living_docs()) {
            (Ok(jobs), Some(ledger)) => spec_orchestrator::open_merge_queue(data_dir, jobs.clone(), ledger)
                .inspect_err(|error| tracing::warn!(%error, "merge queue is unavailable"))
                .ok(),
            _ => None,
        };
        if !soak && let (Some(queue), Some(ledger)) = (&merge_queue, model_fit)
            && let Err(error) = ledger.observe_merge_queue(
            queue, workspace.clone(), artifacts.clone(), sessions.token_usage(),
        ) {
            tracing::warn!(%error, "model-fit queue capture unavailable");
        }
        if !soak && let Some(queue) = &merge_queue {
            merge_queue::host::install(
                &workspace, &work_item_launch, queue, &review_dispatch, &artifacts, work_queue_cancel.clone(),
            );
        }
        let peer_outbound_cancel = tokio_util::sync::CancellationToken::new();
        if !soak {
            // Worker reports queued for chats here by devices this one paired with.
            peer_outbound::spawn(data_dir.to_path_buf(), orchestrator_wakes.clone(), peer_outbound_cancel.clone());
        }
        // Writes a previous run sent to a paired device and never saw answered stay on
        // their chat's count; asking what became of them resumes here, and never resends.
        match peer_call::PeerCallCtx::new(data_dir, workspace.clone(), work_item_launch.clone(), &sessions.agent_tokens()) {
            Ok(ctx) if !soak => ctx.resume(),
            Ok(_) => {}
            Err(error) => tracing::warn!(%error, "peer-calls.json is unavailable; unresolved peer writes are not counted"),
        }
        if !soak {
        let mut work_queue_dispatcher = work_queue::WorkQueueDispatcher::new(
            workspace.clone(),
            work_item_launch.clone(),
            orchestrator_wakes.clone(),
            Some(data_dir.join("work-queue-offers.json")),
        )
        .with_dispatch_records(review_dispatch.clone())
        .with_pr_ticket_cache(pr_ticket_cache.clone());
        // An item the merge queue landed releases the items waiting on it.
        if let Some(queue) = &merge_queue {
            work_queue_dispatcher = work_queue_dispatcher.with_merge_queue(queue.clone());
        }
        work_queue_dispatcher.spawn_watcher(work_queue_cancel.clone());
        }
        // Automatic Manager status reminders are disabled until their delivery
        // can be fenced against role handoff and older hosts.
        pr_ticket_cache.set_merged_wakes(pr_merged_wakes::PrMergedWakes::new(
            data_dir.join("cache/pr-merged-wakes.json"),
            workspace.clone(),
            orchestrator_wakes.clone(),
        ));
        let pr_ticket_sweep = if !soak { Some(pr_ticket_cache.spawn_sweep_loop()) } else { None };
        let external_runs = external_runs::ExternalRuns::new(
            data_dir.join("cache/external-runs-observed.json"),
            workspace.clone(),
            orchestrator_wakes.clone(),
        );
        if !soak {
            let service = Arc::new(agent_tools::AgentToolsService::new(
                sessions.agent_tokens(), workspace.clone(),
                Arc::new(work_outline::WorkOutlineService::new(workspace.clone())), Some(doc_host.clone()),
            ));
            service.set_sessions(sessions.clone());
            service.resume_job_watches();
            service.set_pr_ticket_cache(pr_ticket_cache.clone());
            let cancel = work_queue_cancel.clone();
            tokio::spawn(async move {
                let period = std::time::Duration::from_secs(24 * 60 * 60);
                // Run once after startup settles, then no more than daily for
                // this engine. Waiting a full day after every restart would
                // prevent the sweep on machines that restart more often.
                let mut interval = tokio::time::interval_at(tokio::time::Instant::now() + std::time::Duration::from_secs(60), period);
                loop {
                    tokio::select! {
                        _ = cancel.cancelled() => break,
                        _ = interval.tick() => {}
                    }
                    let service = service.clone();
                    match tokio::task::spawn_blocking(move || service.auto_archive_workers(chrono::Utc::now())).await {
                        Ok(Ok(_)) => {},
                        Ok(Err(error)) => tracing::warn!(%error, "worker archive sweep failed"),
                        Err(error) => tracing::warn!(%error, "worker archive sweep panicked"),
                    }
                }
            });
        }
        if !soak {
            // Retires the copies of replaced directives this device owns.
            directives::retire::spawn(
                workspace.clone(),
                sessions.agent_tokens().pending_handoffs.living_docs(),
                artifacts.clone(),
                data_dir.to_path_buf(),
                work_queue_cancel.clone(),
            );
        }
        // The embedded driver runs under soak and needs the card closed by the engine like a live one.
        if !soak || cfg!(feature = "ui-driver-hooks") {
            // Raises and closes each project's directive review card and notices.
            directives::card::spawn(workspace.clone(), work_queue_cancel.clone());
        }
        if !soak {
            scheduled_tasks.start();
            // Daily Briefing: bindings, feeds, Space editions, retention.
            briefing_sync::spawn(workspace.clone(), artifacts.clone(), scheduled_tasks.clone(), work_queue_cancel.clone());
        }
        {
            let scheduled_tasks = scheduled_tasks.clone();
            spaces_sync.set_space_holds(Arc::new(move || scheduled_tasks.task_space_ids()));
        }
        // Integration binaries drive fake harnesses with no provider to read.
        #[cfg(all(debug_assertions, not(test)))]
        if std::env::var_os("MAST_TEST_QUOTA_GATE_OFF").is_some() {
            sessions.test_disable_quota();
            work_item_launch.test_disable_quota();
        }
        let spec_loop = spec_loop_driver::engine_driver(
            &workspace, &artifacts, sessions.agent_tokens().pending_handoffs.living_docs(),
            // S6: auditors dispatched like reviews; verdicts read from each
            // auditor's latest `report_to_parent`.
            std::sync::Arc::new(spec_audit::ReviewerSpecAuditPort {
                dispatcher: std::sync::Arc::new(review_dispatch.clone()),
                reports: std::sync::Arc::new(orchestrator_wakes.latest_reports()),
                living_docs: sessions.agent_tokens().pending_handoffs.living_docs(),
            }),
            merge_queue.clone(),
            std::sync::Arc::new(spec_project::EngineChatActivity {
                workspace: workspace.clone(),
                sessions: sessions.clone(),
                doc_host: doc_host.clone(),
                build_jobs: build_queue.as_ref().ok().cloned(),
            }),
        );
        Ok(Self {
            scheduled_tasks,
            sessions,
            doc_host,
            workspace,
            registry,
            repos,
            workspace_files,
            terminals,
            project_actions,
            project_document_inventory_gate,
            previews,
            change_requests,
            diff_sync,
            diff_targets,
            spaces_sync,
            uploads,
            agent_accounts,
            managed_accounts,
            device_id,
            local_import,
            external_import,
            external_runs,
            pr_ticket_cache,
            linear,
            pr_review_sync,
            context_usage,
            spec_loop,
            artifacts,
            orchestrator_wakes,
            work_item_launch,
            review_dispatch,
            automatic_manager_handoff,
            credit_fallback,
            _context_swap: context_swap,
            work_queue_cancel,
            peer_outbound_cancel,
            workspace_scope: profile.scope(),
            workflow_pack_receipts: data_dir.join("workflow-pack-receipts"),
            auth: std::sync::Mutex::new(None),
            links: std::sync::Mutex::new(None),
            updater: std::sync::Mutex::new(None),
            updater_wake: std::sync::Mutex::new(None),
            pr_ticket_sweep: std::sync::Mutex::new(pr_ticket_sweep),
            token_usage_retention:std::sync::Mutex::new(token_usage_retention),
            build_queue,
            merge_queue,
            build_queue_task: std::sync::Mutex::new(build_queue_task),
            _instance_lock: lock,
        })
    }

    pub fn workspace_scope(&self) -> WorkspaceScope {
        self.workspace_scope
    }

    /// Start the read-only codespace poller with the user's own `gh`. A test
    /// process, or a machine without `gh`, starts nothing.
    #[cfg(not(test))]
    pub fn start_external_runs(&self) {
        if let Some(runner) = external_runs::SystemGh::new() {
            self.external_runs.start(Arc::new(runner), self.work_queue_cancel.clone());
        }
    }

    #[cfg(test)]
    pub fn start_external_runs(&self) {}

    /// Start the approved-build sweep: every few seconds it turns an approving review verdict
    /// into its one build job, whatever happened to the notification (matrix R2 to R14). It
    /// needs no chat, so a restart or a lost wake only delays it.
    #[cfg(not(test))]
    pub fn start_approved_build_sweep(&self) {
        let Ok(jobs) = &self.build_queue else { return };
        let (tools, jobs, cancel) =
            (self.rpc_service().agent_tools().clone(), jobs.clone(), self.work_queue_cancel.clone());
        tokio::spawn(async move {
            // The sweep links jobs, so it waits for recovery to settle `running` rows first.
            tokio::select! {
                _ = cancel.cancelled() => return,
                _ = jobs.wait_recovered() => {}
            }
            loop {
                tokio::select! {
                    _ = cancel.cancelled() => return,
                    _ = tokio::time::sleep(std::time::Duration::from_secs(5)) => {}
                }
                let (tools, jobs) = (tools.clone(), jobs.clone());
                let _ = tokio::task::spawn_blocking(move || tools.sweep_approved_builds(&jobs)).await;
            }
        });
    }

    #[cfg(test)]
    pub fn start_approved_build_sweep(&self) {}

    /// Attach the auth service (before building the RPC service / relays).
    pub fn set_auth(&self, auth: Auth) {
        *self
            .auth
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(auth);
    }

    /// The attached auth service, or a lazily-created dev-mode one (in-process embeds
    /// that never wired WorkOS still answer AuthStatus honestly).
    pub fn auth(&self) -> Auth {
        let mut slot = self
            .auth
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        slot.get_or_insert_with(|| {
            let dev_user = mast_proto::env::var("MAST_EDGE_TOKEN")
                .ok()
                .filter(|s| !s.trim().is_empty())
                .unwrap_or_else(|| "dev-user".into());
            let mut config = AuthConfig::new("http://localhost:27640", std::env::temp_dir());
            config.dev_user_id = dev_user;
            Auth::new(config)
        })
        .clone()
    }

    /// Attach the peer link cache — enables `targetDeviceId` routing,
    /// [`Self::dial_device`], and the doc host's queued-attachment transfers.
    pub fn set_links(&self, links: Arc<mast_rpc::LinkCache>) {
        self.doc_host.set_links(links.clone());
        *self
            .links
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(links);
    }

    pub fn links(&self) -> Option<Arc<mast_rpc::LinkCache>> {
        self.links
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone()
    }

    /// Attach the release checker (before building the RPC service).
    pub fn set_updater_wake(&self, handle: tokio::task::JoinHandle<()>) {
        *self
            .updater_wake
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(handle);
    }

    pub fn set_updater(&self, updater: mast_update::Updater) {
        *self
            .updater
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(updater);
    }

    pub fn updater(&self) -> Option<mast_update::Updater> {
        self.updater
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone()
    }

    /// A live RPC client to another device's engine through its relay DO (the router's
    /// dial seam). Cached per device; invalidated + re-dialed on failure.
    pub async fn dial_device(
        &self,
        device_id: &str,
    ) -> Result<Arc<mast_rpc::RpcClient>, EngineError> {
        let links = self
            .links()
            .ok_or_else(|| EngineError::Other("peer links unavailable (offline)".into()))?;
        links
            .client(device_id)
            .await
            .map_err(|e| EngineError::Other(e.to_string()))
    }

    /// Start hosting our device room: serve the full RPC surface to relay clients and
    /// warm-open chat docs on nudges (§7 cold-chat command delivery). The token source
    /// re-reads auth on every (re)dial, so token refreshes take effect at reconnect.
    pub fn start_host_relay(&self, edge_url: &str) -> mast_rpc::HostRelay {
        let auth = self.auth();
        let config =
            mast_rpc::HostRelayConfig::new(edge_url, self.device_id.clone(), Arc::new(auth));
        let doc_host = self.doc_host.clone();
        let on_nudge: mast_rpc::NudgeHandler = Arc::new(move |chat_id: String| {
            // Opening the doc joins its room + syncs; drain fires on the change
            // subscription — the command executes with no standing per-chat socket.
            match doc_host.open(&chat_id) {
                Ok(_) => tracing::info!(chat = %chat_id, "nudge: chat doc opened"),
                Err(err) => {
                    tracing::warn!(chat = %chat_id, error = %err, "nudge: open failed")
                }
            }
        });
        mast_rpc::HostRelay::spawn(config, outward_transport(self.rpc_service(), "relay"), on_nudge)
    }

    /// The build queue this engine runs, when `build-queue.json` configures one.
    pub fn build_jobs(&self) -> Result<&build_jobs::BuildJobs, &build_jobs::startup::Unavailable> {
        self.build_queue.as_ref()
    }

    /// The merge queue, when a build queue and the documentation ledger exist.
    pub fn merge_queue(&self) -> Option<&merge_queue::MergeQueue> {
        self.merge_queue.as_ref()
    }

    pub fn rpc_service(&self) -> Arc<EngineRpc> {
        let mut rpc = EngineRpc::new(
            self.sessions.clone(),
            self.doc_host.clone(),
            self.workspace.clone(),
            self.registry.clone(),
            self.repos.clone(),
            self.workspace_files.clone(),
            self.terminals.clone(),
            self.project_actions.clone(),
            self.change_requests.clone(),
            self.diff_sync.clone(),
            self.uploads.clone(),
            self.agent_accounts.clone(),
            self.workspace_scope,
        )
        .with_auth(self.auth())
        .with_project_document_inventory_gate(self.project_document_inventory_gate.clone())
        .with_managed_accounts(self.managed_accounts.clone())
        .with_previews(self.previews.clone())
        .with_external_import(self.external_import.clone())
        .with_pr_ticket_cache(self.pr_ticket_cache.clone())
        .with_external_runs(self.external_runs.clone())
        .with_linear(self.linear.clone())
        .with_pr_review_sync(self.pr_review_sync.clone())
        .with_context_usage(self.context_usage.clone())
        .with_artifacts(self.artifacts.clone())
        .with_work_item_launch(self.work_item_launch.clone())
        .with_review_dispatch(self.review_dispatch.clone())
        .with_orchestrator_wakes(self.orchestrator_wakes.clone());
        rpc = rpc.with_scheduled_tasks(self.scheduled_tasks.clone());
        if let Some(driver) = &self.spec_loop {
            rpc = rpc.with_spec_loop(driver.clone());
        }
        if let Some(queue) = &self.merge_queue {
            rpc = rpc.with_merge_queue(queue.clone());
        }
        rpc = match &self.build_queue {
            Ok(jobs) => rpc.with_build_jobs(jobs.clone()),
            Err(reason) => rpc.without_build_jobs(reason),
        };
        // The offscreen UI driver brings its own queue (test builds only; otherwise `None`).
        if let Some(jobs) = driver_hooks::build_jobs_for(&self.device_id) {
            rpc = rpc.with_build_jobs(jobs);
        }
        {
            // Everything captured here is a plain reader: the sessions engine
            // stores this callback, so nothing in it may lead back to sessions.
            let index_enabled = self.scheduled_tasks.briefing_index_reader();
            let task_names = self.scheduled_tasks.task_names_reader();
            let artifacts = self.artifacts.clone();
            let workspace = self.workspace.clone();
            let text = Arc::new(move |chat_id: &str| {
                let chat = workspace.chat(chat_id).ok().flatten()?;
                if chat.is_background_task_run() {
                    return None;
                }
                let space = chat.space_id?;
                let scope = briefing::SpaceScope(&space);
                let tasks = task_names();
                let entries = briefing::read(
                    &artifacts,
                    &scope,
                    &briefing::BriefingQuery::new(briefing::BriefingKind::ScheduledResults)
                        .index_only(true)
                        .tasks(&tasks),
                    &space,
                )
                .ok()?;
                let outline = mast_doc::materialize_work_outline(&space, &workspace.work_outline_inputs(&space));
                let need = briefing::need_you_in_space(&outline.user_action_requests, &scope, &space);
                briefing::index_line(&entries, need, now_ms()).map(|line| briefing::chat_start_notice(&line))
            });
            self.sessions.set_chat_start_notice(sessions::ChatStartNotice {
                enabled: Arc::new(index_enabled),
                text,
            });
        }
        rpc.work_outline()
            .workflow_pack()
            .set_receipt_dir(self.workflow_pack_receipts.clone());
        if let Some(links) = self.links() {
            rpc = rpc.with_links(links);
        }
        if let Some(updater) = self.updater() {
            rpc = rpc.with_updater(updater);
        }
        if let Some(importer) = self.local_import.clone() {
            rpc = rpc.with_local_import(importer);
        }
        Arc::new(rpc)
    }

    /// Revoke every account-scoped transport before any slower graceful
    /// draining. Connected sockets remain authorized by their handshake, so
    /// clearing credentials alone is not a security boundary.
    pub fn disconnect_edge(&self) {
        self.previews.stop();
        if let Some(links) = self.links() {
            links.disconnect_all();
        }
        self.doc_host.disconnect_edge();
        self.workspace.disconnect_edge();
    }

    #[doc(hidden)]
    pub fn offline_quota_fixture(&self) -> quota_probes::OfflineQuotaFixture {
        quota_probes::OfflineQuotaFixture::new(&self.workspace.store_root())
    }

    /// Graceful teardown: settle live runs (streaming entries stamped `aborted`),
    /// kill live PTYs, stamp our workspace `lastSeenAt`, and flush every open doc
    /// snapshot.
    pub async fn shutdown(&self) {
        self.drain_workers().await;
        self.workspace.shutdown();
        // Break the sessions ⇄ doc-host retain cycle after shutdown.
        self.sessions.clear_doc_host();
    }

    async fn drain_workers(&self) {
        self.automatic_manager_handoff.cancel();
        self.credit_fallback.cancel();
        let retention=self.token_usage_retention.lock().unwrap_or_else(std::sync::PoisonError::into_inner).take();
        if let Some(retention)=retention{retention.abort();let _=retention.await;}
        self.scheduled_tasks.shutdown().await;
        self.previews.shutdown().await;
        // A run interruption transitions its chat to Idle, and Idle normally
        // releases the next queued row. Freeze first so quitting never starts
        // recovered work while the engine is being torn down.
        self.doc_host.pause_all_queues();
        self.orchestrator_wakes.shutdown();
        let build_queue_task = self.build_queue_task.lock().unwrap_or_else(std::sync::PoisonError::into_inner).take();
        if let Some(mut task) = build_queue_task {
            // Aborting would leave a blocking pass running against a torn-down engine, so ask the
            // loop to stop and wait for the pass in flight; only a stuck host call is left behind.
            if let Ok(jobs) = &self.build_queue {
                jobs.stop();
            }
            if tokio::time::timeout(std::time::Duration::from_secs(30), &mut task).await.is_err() {
                tracing::warn!("build queue pass did not finish; leaving it behind");
                task.abort();
            }
        }
        self.work_queue_cancel.cancel();
        self.peer_outbound_cancel.cancel();
        self.sessions.shutdown().await;
        self.terminals.shutdown();
        self.agent_accounts.shutdown();
        self.managed_accounts.shutdown();
        self.change_requests.shutdown();
        let sweep = self
            .pr_ticket_sweep
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .take();
        if let Some(sweep) = sweep {
            sweep.abort();
            let _ = sweep.await;
        }
        // Cancel + await every worker that can reach Edge before flushing: a
        // replaced synced runtime must not keep polling releases or draining
        // the attachment outbox under the old identity after Local boots.
        let wake = self
            .updater_wake
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .take();
        if let Some(wake) = wake {
            wake.abort();
            let _ = wake.await;
        }
        let updater = self
            .updater
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .take();
        if let Some(updater) = updater {
            updater.shutdown().await;
        }
        self.diff_sync.shutdown().await;
        self.workspace_files.shutdown().await;
        self.spaces_sync.shutdown().await;
        self.doc_host.shutdown_workers().await;
        self.doc_host.flush_all();
        self.orchestrator_wakes.flush_receipts().await;
    }
}

pub struct Engine {
    pub config: EngineConfig,
}

/// A fully assembled identity-scoped engine plus the relay handle whose lifetime
/// keeps this device reachable. Used by both the headless server and the headed
/// in-process engine so their production authentication paths cannot diverge.
pub struct EngineRuntime {
    core: EngineCore,
    host_relay: std::sync::Mutex<Option<mast_rpc::HostRelay>>,
}

/// IPC-only lifecycle control owned by `zeron headless`. The regular
/// [`EngineRpc`] deliberately does not expose this method, so a viewport
/// attached to another headed process cannot shut down that process's engine.
struct HeadlessRpc {
    inner: Arc<dyn RpcService>,
    stop_tx: tokio::sync::mpsc::UnboundedSender<()>,
}

#[async_trait]
impl RpcService for HeadlessRpc {
    async fn handle(&self, method: &str, params: serde_json::Value) -> Result<RpcReply, RpcError> {
        if method != methods::STOP_ENGINE {
            return self.inner.handle(method, params).await;
        }

        let stop_tx = self.stop_tx.clone();
        // Let the unary success frame reach the client before `Engine::run`
        // aborts the IPC server and drains the runtime.
        tokio::spawn(async move {
            tokio::time::sleep(std::time::Duration::from_millis(500)).await;
            let _ = stop_tx.send(());
        });
        RpcReply::value(&serde_json::json!({ "ok": true }))
    }
}

impl EngineRuntime {
    pub fn core(&self) -> &EngineCore {
        &self.core
    }

    pub fn workspace_scope(&self) -> WorkspaceScope {
        self.core.workspace_scope()
    }

    pub fn disconnect_edge(&self) {
        // Revoke remote reachability before graceful draining. Sessions may
        // need time to settle; no authenticated relay RPC may enter during
        // that window after sign-out.
        self.host_relay
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .take();
        self.core.disconnect_edge();
    }

    pub async fn shutdown(&self) {
        self.disconnect_edge();
        self.core.shutdown().await;
    }
}

impl Drop for EngineRuntime {
    fn drop(&mut self) {
        self.host_relay
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .take();
    }
}

impl Engine {
    pub fn new(config: EngineConfig) -> Self {
        Self { config }
    }

    /// Resolve the shared dev/WorkOS auth configuration for headed and headless
    /// modes. A clean WorkOS boot deliberately avoids probing Edge: signed-out
    /// installations must be able to start locally without network access.
    pub async fn build_auth(config: &EngineConfig) -> Auth {
        mast_proto::env::assert_test_home_isolated(&config.data_dir);
        let mut auth_config = AuthConfig::new(config.edge_url.clone(), config.data_dir.clone());
        auth_config.workos_client_id = config.workos_client_id.clone();
        if let Ok(base) = mast_proto::env::var("MAST_WORKOS_API_BASE")
            && !base.trim().is_empty()
        {
            auth_config.workos_api_base = base.trim().to_owned();
        }
        auth_config.callback_port = Some(
            mast_proto::env::var("MAST_CALLBACK_PORT")
                .ok()
                .and_then(|p| p.parse().ok())
                .unwrap_or(27641),
        );
        if let Some(token) = &config.edge_token {
            auth_config.dev_user_id = token.clone();
        }
        Auth::new(auth_config)
    }

    /// Capture the workspace boundary once, before refresh or sign-in can mutate auth.
    pub fn initial_workspace_scope(auth: &Auth) -> WorkspaceScope {
        if !auth.edge_configured() {
            WorkspaceScope::Local
        } else if !auth.workos_enabled() {
            WorkspaceScope::Development
        } else if auth.loaded_workos_session() {
            WorkspaceScope::Synced
        } else {
            WorkspaceScope::Local
        }
    }

    /// Resolve a profile for the captured scope. A synced session without an
    /// organization returns `None` until onboarding selects one; it never falls
    /// through to the local or development profile.
    pub fn resolve_profile(
        config: &EngineConfig,
        auth: &Auth,
        scope: WorkspaceScope,
    ) -> Result<Option<EngineProfile>, EngineError> {
        match scope {
            WorkspaceScope::Local => EngineProfile::local(&config.data_dir).map(Some),
            WorkspaceScope::Development => {
                let dev_token_org = config
                    .edge_token
                    .as_deref()
                    .and_then(|token| token.split_once('@'))
                    .map(|(_, org)| org.to_string())
                    .filter(|org| !org.is_empty());
                let org_id = dev_token_org
                    .or(config.org_id.clone())
                    .unwrap_or_else(|| env_or("MAST_ORG_ID", DEFAULT_ORG_ID));
                let user_id = auth
                    .user_id()
                    .unwrap_or_else(|| env_or("MAST_USER_ID", DEFAULT_USER_ID));
                Ok(Some(EngineProfile::development(
                    &config.data_dir,
                    &org_id,
                    &user_id,
                )))
            }
            WorkspaceScope::Synced => {
                let state = auth.state();
                let Some(user) = state.user() else {
                    return Err(EngineError::Other(
                        "captured synced session no longer exposes its user identity".into(),
                    ));
                };
                let Some(org_id) = state.org_id() else {
                    return Ok(None);
                };
                Ok(Some(EngineProfile::synced(
                    &config.data_dir,
                    org_id,
                    &user.id,
                )))
            }
        }
    }

    /// Resolve the one-shot identity served before profile stores are available.
    pub fn engine_info(
        config: &EngineConfig,
        workspace_scope: WorkspaceScope,
    ) -> Result<EngineInfo, EngineError> {
        mast_proto::env::assert_test_home_isolated(&config.data_dir);
        std::fs::create_dir_all(&config.data_dir)?;
        Ok(EngineInfo {
            device_id: load_or_create_device_id(&config.data_dir)?,
            workspace_scope,
            cursor_sdk_version: Some(mast_harness::CursorHarness::sdk_version().into()),
            // Before any profile is open: the last probe-based stamp this
            // process made, else the static list.
            capabilities: instruction_delivery::last_advertised_capabilities()
                .unwrap_or_else(mast_proto::capabilities::current),
        })
    }

    /// Open one already-resolved profile. Synced profiles always keep their
    /// Edge supervisors alive; temporary token or network failures are runtime
    /// states, not a reason to permanently assemble an offline engine.
    pub async fn assemble_runtime(
        config: &EngineConfig,
        auth: Auth,
        profile: EngineProfile,
    ) -> anyhow::Result<EngineRuntime> {
        Self::assemble_runtime_inner(config, auth, profile, None).await
    }

    /// Like [`Self::assemble_runtime`], but against an [`InstanceLock`] the
    /// caller already holds on the profile's device root (headed bootstrap
    /// acquires it before binding IPC).
    pub async fn assemble_runtime_with_lock(
        config: &EngineConfig,
        auth: Auth,
        profile: EngineProfile,
        lock: InstanceLock,
    ) -> anyhow::Result<EngineRuntime> {
        Self::assemble_runtime_inner(config, auth, profile, Some(lock)).await
    }

    async fn assemble_runtime_inner(
        config: &EngineConfig,
        auth: Auth,
        profile: EngineProfile,
        lock: Option<InstanceLock>,
    ) -> anyhow::Result<EngineRuntime> {
        let edge_enabled = match profile.scope() {
            WorkspaceScope::Local => false,
            WorkspaceScope::Synced => {
                // Validate the persisted session in the BACKGROUND: the probe
                // still transitions auth to SignedOut on definitive revocation
                // (and warms the single-flight refresh every first dial waits
                // on), but assembly — and the viewport blocked on it — no
                // longer stalls on a WorkOS round trip that can take seconds
                // on a bad link. Everything shown at boot is local anyway.
                let auth_probe = auth.clone();
                tokio::spawn(async move {
                    let _ = auth_probe.access_token().await;
                });
                true
            }
            // Dev Auth always exposes `dev_user_id` as its synthetic access
            // token, including when WorkOS was merely disabled with
            // MAST_WORKOS_CLIENT_ID="". Only an explicitly configured,
            // non-empty bearer opts this runtime into Edge rooms and relays.
            WorkspaceScope::Development => config
                .edge_token
                .as_deref()
                .is_some_and(|token| !token.trim().is_empty()),
        };
        if edge_enabled {
            // OS network-path events (macOS NWPathMonitor): the instant the
            // path returns every parked reconnect backoff redials, and while
            // the OS says there is no path the dial loops park instead of
            // burning attempts. No-op on platforms without a monitor.
            mast_sync::net_path::spawn_path_monitor();
        }
        let device_id = load_or_create_device_id(profile.device_root())?;
        let edge = edge_enabled.then(|| {
            EdgeConfig::new(config.edge_url.clone(), Arc::new(auth.clone())).with_device(device_id)
        });

        let preview_org = profile.org_id().to_string();
        #[cfg(feature = "startup-bench")]
        let registry_started = std::time::Instant::now();
        let registry = Arc::new(registry::profile_registry(
            profile.store_root().join("model-discovery"),
        ));
        #[cfg(feature = "startup-bench")]
        eprintln!(
            "BENCH phase | model_registry_setup | ms={:.3}",
            registry_started.elapsed().as_secs_f64() * 1000.0
        );
        #[cfg(feature = "startup-bench")]
        let assembly_started = std::time::Instant::now();
        let core = match lock {
            Some(lock) => EngineCore::assemble_with_profile_locked(
                profile,
                registry,
                config.default_harness,
                edge.clone(),
                lock,
            )?,
            None => EngineCore::assemble_with_profile(
                profile,
                registry,
                config.default_harness,
                edge.clone(),
            )?,
        };
        #[cfg(feature = "startup-bench")]
        eprintln!(
            "BENCH phase | core_assembly | ms={:.3}",
            assembly_started.elapsed().as_secs_f64() * 1000.0
        );
        #[cfg(feature = "startup-bench")]
        eprintln!(
            "BENCH event | core_assembled | us={}",
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_micros()
        );
        core.set_auth(auth.clone());
        // Stamp per-harness Work Outline instruction tokens once the CLI
        // probes (`claude --help`, `codex --version`) have run — blocking, so
        // off the runtime; boot kept the previous stamp meanwhile. Restamp
        // again whenever the harness registry changes (enablement, install).
        instruction_delivery::restamp_on_registry_change(&core.workspace, &core.registry);
        let preview_workspace = core.workspace.clone();
        let preview_device = core.device_id.clone();
        let projects = Arc::new(move || {
            preview_workspace
                .read_chats()
                .unwrap_or_default()
                .into_iter()
                .filter(|chat| chat.device_id == preview_device)
                .filter_map(|chat| chat.cwd.map(std::path::PathBuf::from))
                // Preview discovery is a periodic background task, not an
                // explicit request to inspect the chat's folder. Historical
                // imports can retain HOME (or a privacy-managed child) as
                // their cwd, so keep those roots out before the preview
                // scanner canonicalizes or compares anything on disk.
                .filter(|path| preview_project_path_allowed(path))
                .collect()
        });
        let preview_signaling = edge_enabled.then(|| mast_preview::signaling::Config {
            edge_url: config.edge_url.clone(),
            org_id: preview_org,
            tokens: Arc::new(auth.clone()),
        });
        core.previews.start(projects, preview_signaling).await;
        if !mast_harness::soak::enabled() {
            core.start_external_runs();
            core.start_approved_build_sweep();
        }
        // Mast is built from source; do not poll the upstream release feed.
        tracing::info!(device_id = %core.device_id, "engine core assembled");
        // Managed ACP adapters install in the background at boot (agents
        // whose CLI is present but whose adapter isn't yet), so a first chat
        // never waits on — or dies inside — an npm run.
        if !mast_harness::soak::enabled() {
            mast_harness::acp::prewarm_managed_adapters();
        }

        let host_relay = edge.as_ref().map(|edge| {
            let mut link_config =
                mast_rpc::LinkCacheConfig::new(edge.url.clone(), Arc::new(auth.clone()));
            // Registry-dark dial gate: devices with no recent presence fail
            // fast with zero dials; presence returning un-parks them (the
            // peer-alive hook below clears any cooldown at the same moment).
            let workspace_for_liveness = core.workspace.clone();
            link_config.liveness = Some(Arc::new(move |device_id: &str| {
                workspace_for_liveness.peer_liveness(device_id)
            }));
            let links = mast_rpc::LinkCache::new(link_config);
            let links_for_presence = links.clone();
            core.workspace
                .set_peer_alive_hook(Arc::new(move |device_id: &str| {
                    links_for_presence.reset_cooldown(device_id);
                }));
            core.set_links(links);
            core.start_host_relay(&edge.url)
        });

        Ok(EngineRuntime {
            core,
            host_relay: std::sync::Mutex::new(host_relay),
        })
    }

    /// Run until ctrl-c: auth (dev or WorkOS), sessions engine + doc host + command
    /// executor, IPC server, and — when edge+auth are ready — the device-room host
    /// relay + peer link cache (targetDeviceId routing).
    pub async fn run(self) -> anyhow::Result<()> {
        let config = self.config;
        mast_proto::env::assert_test_home_isolated(&config.data_dir);
        tracing::info!(data_dir = %config.data_dir.display(), "engine starting");
        perf_probe::init_from_env();

        std::fs::create_dir_all(&config.data_dir)?;
        let auth = Self::build_auth(&config).await;
        let mut auth_state = auth.watch_state();
        let workspace_scope = Self::initial_workspace_scope(&auth);
        if mast_harness::soak::enabled() {
            // Soak runs only on the signed-out Local profile: a found WorkOS
            // session (or dev auth) means this is not the isolated scratch dir.
            if workspace_scope != WorkspaceScope::Local {
                anyhow::bail!(
                    "soak mode refused: workspace scope is {workspace_scope:?}, expected Local (a session was found)"
                );
            }
            mast_harness::soak::preflight()
                .map_err(|e| anyhow::anyhow!("soak mode refused: {e}"))?;
            tokio::spawn(async {
                let mut last = mast_harness::git_spawn_count();
                loop {
                    tokio::time::sleep(std::time::Duration::from_secs(30)).await;
                    let now = mast_harness::git_spawn_count();
                    tracing::info!(
                        git_spawns_total = now,
                        git_spawns_30s = now - last,
                        "soak: git spawns"
                    );
                    last = now;
                }
            });
        }
        let mut profile = Self::resolve_profile(&config, &auth, workspace_scope)?;
        let _refresh_loop = auth.spawn_refresh_loop();

        // A captured cloud session without an organization must finish onboarding
        // before its profile can open. A clean signed-out install is local and never
        // enters the terminal sign-in flow.
        if workspace_scope == WorkspaceScope::Synced && profile.is_none() {
            terminal_sign_in(&auth).await?;
            profile = Self::resolve_profile(&config, &auth, workspace_scope)?;
        }
        let profile = profile
            .ok_or_else(|| EngineError::Other("synced workspace profile is not ready".into()))?;

        // A daemon exists to serve this port, so a bind failure is fatal here —
        // unlike the headed app, which can still work over its in-process
        // transport (see `serve_ipc`). The port is bound before assembly (see
        // `assemble_and_serve_ipc`).
        let (stop_tx, mut stop_rx) = tokio::sync::mpsc::unbounded_channel();
        let ServedIpc { assembled: runtime, service, server, .. } = assemble_and_serve_ipc(
            config.ipc_port,
            || Self::assemble_runtime(&config, auth, profile),
            |runtime: &EngineRuntime| -> Arc<dyn RpcService> {
                Arc::new(HeadlessRpc {
                    inner: runtime.core().rpc_service(),
                    stop_tx,
                })
            },
        )
        .await?;
        // Opt-in direct link for a paired peer (see `peer_link`): off unless
        // `MAST_PEER_LISTEN` names a loopback or tailnet address.
        let peer_listen = mast_proto::env::var("MAST_PEER_LISTEN")
            .ok()
            .map(|v| v.trim().to_string())
            .filter(|v| !v.is_empty());
        let _peer_link = match peer_listen {
            Some(listen) => {
                // A synced engine would sync what a peer writes and could host
                // chats on the account's other devices, so the link is for
                // signed-out engines only.
                if workspace_scope != WorkspaceScope::Local {
                    anyhow::bail!("MAST_PEER_LISTEN needs a signed-out engine; run `mast logout` or unset it");
                }
                let addr: std::net::SocketAddr = listen
                    .parse()
                    .map_err(|e| EngineError::Other(format!("MAST_PEER_LISTEN {listen:?}: {e}")))?;
                let registry = peer_link::PeerRegistry::open(&config.data_dir)?;
                // Reports of workers a peer started go back to that peer's chat.
                runtime.core().orchestrator_wakes.set_remote_reports(registry.clone());
                Some(peer_link::serve_peer_link(addr, registry, service).await?)
            }
            None => None,
        };

        tokio::select! {
            result = shutdown_signal() => result?,
            requested = stop_rx.recv() => {
                if requested.is_some() {
                    tracing::info!("headless shutdown requested over IPC");
                }
            }
            _ = wait_for_signed_out(&mut auth_state), if workspace_scope == WorkspaceScope::Synced => {
                // Edge transports observe the same auth signal and close at
                // once. Leave a brief reply window for a SignOut RPC before
                // the localhost server itself is aborted.
                runtime.disconnect_edge();
                tracing::info!("headless authentication revoked; stopping synced runtime");
                tokio::time::sleep(std::time::Duration::from_millis(100)).await;
            }
        }
        tracing::info!("shutting down");
        server.abort();
        runtime.shutdown().await;
        Ok(())
    }
}

fn preview_project_path_allowed(path: &Path) -> bool {
    !repos::is_automatic_access_blocked(path)
}

#[cfg(test)]
mod preview_privacy_tests {
    use super::*;

    #[test]
    fn preview_projects_exclude_home_and_privacy_managed_children() {
        let home = repos::home_dir();
        assert!(!preview_project_path_allowed(&home));
        assert!(!preview_project_path_allowed(&home.join("Music")));
        assert!(!preview_project_path_allowed(&home.join("Pictures")));
        assert!(preview_project_path_allowed(&home.join("Projects")));
    }
}

async fn wait_for_signed_out(state: &mut tokio::sync::watch::Receiver<AuthState>) {
    loop {
        if matches!(&*state.borrow(), AuthState::SignedOut) {
            return;
        }
        if state.changed().await.is_err() {
            return;
        }
    }
}

/// Ctrl-C or SIGTERM. systemd/launchd stop (and the auto-updater's service
/// restart) deliver SIGTERM — without catching it the daemon dies mid-write
/// and every stop takes the crash-recovery path instead of the graceful drain.
async fn shutdown_signal() -> std::io::Result<()> {
    let mut sigterm =
        tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate())?;
    tokio::select! {
        result = tokio::signal::ctrl_c() => result,
        _ = sigterm.recv() => Ok(()),
    }
}

/// Serve the typed RPC on the localhost IPC port.
///
/// Both engines call this: the headless daemon, and the headed app's embedded
/// engine. That second case is the point — an embedded engine that keeps the
/// port to itself forces anyone wanting a second viewport (the terminal app) to
/// stop the desktop app, start a daemon, and start it again in the right order.
/// Serving here means any viewport can just attach.
///
/// Localhost only, exactly as before: this widens *which process* can serve the
/// port, not who can reach it.
pub async fn serve_ipc(
    port: u16,
    service: std::sync::Arc<dyn mast_rpc::RpcService>,
) -> std::io::Result<tokio::task::JoinHandle<()>> {
    Ok(bind_ipc(port).await?.serve(service))
}

/// Bind the localhost IPC port and record it for agent-tool injection,
/// without serving yet.
///
/// A Run gets its `mast mcp` server (Claude `--mcp-config`, Codex `-c
/// mcp_servers`, ACP `mcpServers`) only once this process has a bound port
/// ([`agent_tools::bound_ipc_port`]). Engine assembly already starts Runs:
/// boot recovery revives turns an engine restart interrupted, and queue
/// drains and wakes fire. The port must therefore be bound before assembly,
/// or those Runs launch with no agent tools at all. Clients that connect
/// before [`IpcListener::serve`] wait in the listen backlog.
pub async fn bind_ipc(port: u16) -> std::io::Result<IpcListener> {
    let listener = tokio::net::TcpListener::bind(("127.0.0.1", port)).await?;
    if let Ok(addr) = listener.local_addr() {
        agent_tools::note_bound_ipc_port(addr.port());
    }
    tracing::info!(port, "IPC port bound");
    Ok(IpcListener { listener })
}

/// An engine assembled and served on the IPC port by [`assemble_and_serve_ipc`].
pub struct ServedIpc<T> {
    pub assembled: T,
    /// The service now serving the port.
    pub service: std::sync::Arc<dyn mast_rpc::RpcService>,
    pub server: tokio::task::JoinHandle<()>,
    /// The port actually bound.
    pub port: Option<u16>,
}

/// The daemon's startup order: bind the IPC port, then `assemble`, then
/// serve the assembled engine's service on that port.
///
/// The order is the point (bug 67202af1). Assembly starts Runs: boot
/// recovery revives turns an engine restart interrupted, and queue drains and
/// wakes fire. A Run started before this process has a bound port gets no
/// agent tools ([`bind_ipc`]). [`Engine::run`] starts only through here.
pub async fn assemble_and_serve_ipc<T, Fut>(
    port: u16,
    assemble: impl FnOnce() -> Fut,
    service: impl FnOnce(&T) -> std::sync::Arc<dyn mast_rpc::RpcService>,
) -> anyhow::Result<ServedIpc<T>>
where
    Fut: std::future::Future<Output = anyhow::Result<T>>,
{
    let ipc = bind_ipc(port).await?;
    let port = ipc.port();
    let assembled = assemble().await?;
    let service = service(&assembled);
    let server = ipc.serve(service.clone());
    Ok(ServedIpc { assembled, service, server, port })
}

/// A bound IPC port from [`bind_ipc`], not yet serving.
pub struct IpcListener {
    listener: tokio::net::TcpListener,
}

impl IpcListener {
    /// The port actually bound (resolves a requested port 0).
    pub fn port(&self) -> Option<u16> {
        self.listener.local_addr().ok().map(|addr| addr.port())
    }

    /// Serve the typed RPC on this port.
    pub fn serve(
        self,
        service: std::sync::Arc<dyn mast_rpc::RpcService>,
    ) -> tokio::task::JoinHandle<()> {
        tracing::info!(port = self.port(), "IPC server listening");
        let service = if perf_probe::enabled() {
            std::sync::Arc::new(perf_probe::ProbedService(service))
        } else {
            service
        };
        tokio::spawn(mast_rpc::serve_ws_listener(
            self.listener,
            outward_transport(service, "local IPC"),
        ))
    }
}

/// Wrap a service for a transport other than the app's own in-process one, so
/// [`mast_rpc::HUMAN_ONLY_METHODS`] are refused there.
pub fn outward_transport(
    service: std::sync::Arc<dyn mast_rpc::RpcService>,
    transport: &'static str,
) -> std::sync::Arc<dyn mast_rpc::RpcService> {
    human_only::HumanOnlyGate::new(service, transport)
}

/// Block until the WorkOS session is signed in AND org-scoped. On a TTY, print the
/// headless (paste-code) sign-in URL, read the pasted `state.code` from stdin, and
/// run workspace onboarding (create / auto-join / numbered picker). Off a TTY this
/// errors immediately — a daemon under systemd/launchd must load the session that
/// `mast login` persisted, never wait on a prompt nobody can see.
pub async fn terminal_sign_in(auth: &Auth) -> Result<(), EngineError> {
    use std::io::IsTerminal;
    let interactive = std::io::stdin().is_terminal();
    let mut state_rx = auth.watch_state();
    let mut stdin_reader: Option<tokio::task::JoinHandle<()>> = None;
    let mut org_reader: Option<tokio::task::JoinHandle<()>> = None;
    loop {
        let state = state_rx.borrow().clone();
        match state {
            AuthState::SignedIn { user, org_id } => {
                tracing::info!(email = %user.email, org = org_id.as_deref().unwrap_or("<none>"),
                    "auth: session ready");
                break;
            }
            AuthState::NeedsOrganization { user } => {
                if !interactive {
                    // No reader tasks have been spawned on this path (both spawns
                    // are TTY-gated), so an early return leaks nothing.
                    return Err(EngineError::Other(format!(
                        "signed in as {} but no workspace is selected — run `mast login` on this machine to pick one",
                        user.email
                    )));
                }
                if org_reader.is_none() {
                    // Workspace onboarding on the TTY (old zeron's
                    // `backend login` flow): create if none, auto-join a
                    // single membership, numbered picker otherwise.
                    println!("Signed in as {}.", user.email);
                    org_reader = Some(tokio::spawn(run_org_onboarding(auth.clone())));
                }
            }
            AuthState::SignedOut => {
                if !interactive {
                    return Err(EngineError::Other(
                        "not signed in — run `mast login` on this machine first".into(),
                    ));
                }
                if stdin_reader.is_none() {
                    let url = auth.start_headless_sign_in();
                    if url.is_empty() {
                        return Err(EngineError::Other(
                            "Set MAST_EDGE_URL, MAST_WORKOS_CLIENT_ID, and MAST_WORKOS_API_BASE to enable sign-in."
                                .into(),
                        ));
                    }
                    println!("Sign in to Mast:\n\n  {url}\n");
                    println!("Then paste the code shown in the browser here and press enter.");
                    let auth = auth.clone();
                    stdin_reader = Some(tokio::spawn(async move {
                        loop {
                            let Some(line) = read_stdin_line().await else {
                                return;
                            };
                            let pasted = line.trim();
                            if pasted.is_empty() {
                                continue;
                            }
                            match auth.complete_sign_in(pasted).await {
                                Ok(()) => return,
                                Err(err) => println!("Sign-in failed: {err}"),
                            }
                        }
                    }));
                }
            }
        }
        if state_rx.changed().await.is_err() {
            break;
        }
    }
    if let Some(reader) = stdin_reader {
        reader.abort();
    }
    if let Some(reader) = org_reader {
        reader.abort();
    }
    Ok(())
}

/// One line from stdin (blocking read off the runtime). `None` = stdin closed.
async fn read_stdin_line() -> Option<String> {
    tokio::task::spawn_blocking(|| {
        let mut line = String::new();
        match std::io::stdin().read_line(&mut line) {
            Ok(0) | Err(_) => None, // EOF / error
            Ok(_) => Some(line),
        }
    })
    .await
    .ok()
    .flatten()
}

/// TTY workspace onboarding for an org-less session (ports old zeron's
/// `backend login` flow): no memberships → prompt a name and create; exactly
/// one → auto-join; several → numbered picker. Success flips the auth state to
/// `SignedIn`, which ends [`wait_for_sign_in`]'s wait (and aborts this task).
async fn run_org_onboarding(auth: Auth) {
    let orgs = match auth.list_orgs().await {
        Ok(orgs) => orgs,
        Err(err) => {
            println!(
                "Could not list workspaces ({err}) — create or select one from the Mast UI to continue."
            );
            return;
        }
    };
    match orgs.len() {
        0 => {
            println!("No workspaces yet — name your new workspace and press enter:");
            loop {
                let Some(line) = read_stdin_line().await else {
                    return;
                };
                let name = line.trim();
                if name.is_empty() {
                    continue;
                }
                match auth.create_org(name).await {
                    Ok(()) => return,
                    Err(err) => println!("Creating workspace failed: {err}"),
                }
            }
        }
        1 => {
            let only = &orgs[0];
            println!("Joining workspace \"{}\"…", only.name);
            if let Err(err) = auth.select_org(&only.organization_id).await {
                println!("Joining workspace failed: {err}");
            }
        }
        _ => {
            println!("\nYour workspaces:");
            for (index, org) in orgs.iter().enumerate() {
                println!("  {}. {}", index + 1, org.name);
            }
            println!("Pick a workspace [1-{}]:", orgs.len());
            loop {
                let Some(line) = read_stdin_line().await else {
                    return;
                };
                let choice = line
                    .trim()
                    .parse::<usize>()
                    .ok()
                    .and_then(|n| n.checked_sub(1))
                    .and_then(|index| orgs.get(index));
                let Some(org) = choice else {
                    println!("Pick a workspace [1-{}]:", orgs.len());
                    continue;
                };
                match auth.select_org(&org.organization_id).await {
                    Ok(()) => return,
                    Err(err) => println!("Joining workspace failed: {err}"),
                }
            }
        }
    }
}

/// Best-effort human name for this device's registry row.
fn local_device_name(device_id: &str) -> String {
    select_local_device_name(
        [
            mast_proto::env::var("MAST_DEVICE_NAME").ok(),
            native_friendly_device_name(),
            std::env::var("HOSTNAME").ok(),
            gethostname::gethostname().into_string().ok(),
            std::fs::read_to_string("/etc/hostname").ok(),
        ],
        device_id,
        std::env::consts::OS,
    )
}

fn select_local_device_name(
    candidates: impl IntoIterator<Item = Option<String>>,
    device_id: &str,
    platform: &str,
) -> String {
    candidates
        .into_iter()
        .flatten()
        .map(|name| name.trim().to_string())
        .find(|name| !name.is_empty())
        .unwrap_or_else(|| {
            let platform = match platform {
                "macos" => "macOS",
                "linux" => "Linux",
                _ => "Local",
            };
            let short_id: String = device_id.chars().take(8).collect();
            format!("{platform} device {short_id}")
        })
}

#[cfg(target_os = "macos")]
fn native_friendly_device_name() -> Option<String> {
    let output = mast_harness::command("/usr/sbin/scutil")
        .args(["--get", "ComputerName"])
        .output()
        .ok()?;
    output
        .status
        .success()
        .then(|| String::from_utf8_lossy(&output.stdout).into_owned())
}

#[cfg(not(target_os = "macos"))]
fn native_friendly_device_name() -> Option<String> {
    None
}

#[cfg(test)]
mod device_name_tests {
    use super::select_local_device_name;

    fn name(candidates: &[Option<&str>], device_id: &str, platform: &str) -> String {
        select_local_device_name(
            candidates
                .iter()
                .map(|candidate| candidate.map(str::to_string)),
            device_id,
            platform,
        )
    }

    #[test]
    fn explicit_override_wins_and_is_trimmed() {
        assert_eq!(
            name(
                &[Some("  Studio Mac  "), Some("system-host")],
                "17bc0aa2-rest",
                "macos"
            ),
            "Studio Mac"
        );
    }

    #[test]
    fn native_friendly_name_wins_over_hostnames() {
        assert_eq!(
            name(
                &[
                    None,
                    Some("MacBook Pro de Jose"),
                    None,
                    Some("MacBook-Pro.local"),
                ],
                "17bc0aa2-rest",
                "macos"
            ),
            "MacBook Pro de Jose"
        );
    }

    #[test]
    fn the_first_non_blank_candidate_name_is_used() {
        assert_eq!(
            name(
                &[None, Some("DESKTOP-123"), Some("shell-host")],
                "17bc0aa2-rest",
                "linux"
            ),
            "DESKTOP-123"
        );
    }

    #[test]
    fn blank_candidates_are_ignored() {
        assert_eq!(
            name(
                &[Some("  "), None, Some("\n"), Some("linux-box")],
                "17bc0aa2-rest",
                "linux"
            ),
            "linux-box"
        );
    }

    #[test]
    fn final_fallback_is_platform_specific_and_distinct() {
        assert_eq!(
            name(&[None, Some(" ")], "17bc0aa2-rest", "linux"),
            "Linux device 17bc0aa2"
        );
    }
}

/// Trimmed env var or the given default.
fn env_or(key: &str, default: &str) -> String {
    mast_proto::env::var(key)
        .ok()
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| default.to_string())
}

/// Stable per-installation device id, persisted at `{data_dir}/device-id`.
fn load_or_create_device_id(data_dir: &Path) -> Result<String, EngineError> {
    std::fs::create_dir_all(data_dir)?;
    // EngineInfo is resolved before the lifetime InstanceLock is acquired, so
    // identity creation and legacy repair need their own short critical section.
    // The OS releases this lock after a crash; unlike a create_new lockfile it
    // cannot strand an installation permanently.
    let _identity_lock = DeviceIdentityLock::acquire(data_dir)?;
    let path = data_dir.join("device-id");
    let recovering_empty = match std::fs::read_to_string(&path) {
        Ok(id) if !id.trim().is_empty() => return Ok(id.trim().to_string()),
        // Older releases used truncate+write. A crash between those operations
        // left a zero-byte file that is safe to replace with a fresh identity.
        Ok(_) => true,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => false,
        Err(err) => return Err(err.into()),
    };

    let id = new_id();
    let temp_path = data_dir.join(format!(
        ".device-id.tmp-{}-{}",
        std::process::id(),
        new_id()
    ));
    let write_result = (|| -> Result<(), EngineError> {
        let mut temp = std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&temp_path)?;
        temp.write_all(id.as_bytes())?;
        temp.sync_all()?;
        Ok(())
    })();
    if let Err(err) = write_result {
        let _ = std::fs::remove_file(&temp_path);
        return Err(err);
    }

    // Fresh installs use create-if-absent. Legacy empty files need an atomic
    // same-directory replacement under the identity lock.
    let publish_result = if recovering_empty {
        match std::fs::read_to_string(&path) {
            Ok(id) if !id.trim().is_empty() => {
                let _ = std::fs::remove_file(&temp_path);
                return Ok(id.trim().to_string());
            }
            Ok(_) => replace_empty_device_id(&temp_path, &path),
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
                std::fs::hard_link(&temp_path, &path)
            }
            Err(err) => Err(err),
        }
    } else {
        std::fs::hard_link(&temp_path, &path)
    };
    let _ = std::fs::remove_file(&temp_path);
    match publish_result {
        Ok(()) => Ok(id),
        Err(err) if err.kind() == std::io::ErrorKind::AlreadyExists => {
            let winner = std::fs::read_to_string(&path)?;
            if winner.trim().is_empty() {
                Err(EngineError::Other(format!(
                    "invalid device identity {}: file is empty",
                    path.display()
                )))
            } else {
                Ok(winner.trim().to_string())
            }
        }
        Err(err) => Err(err.into()),
    }
}

struct DeviceIdentityLock {
    _file: std::fs::File,
}

impl DeviceIdentityLock {
    fn acquire(data_dir: &Path) -> Result<Self, EngineError> {
        let path = data_dir.join("device-id.lock");
        let mut options = std::fs::OpenOptions::new();
        options.read(true).write(true).create(true).truncate(false);

        let file = options.open(&path)?;

        {
            use std::os::unix::io::AsRawFd;
            loop {
                if unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_EX) } == 0 {
                    break;
                }
                let err = std::io::Error::last_os_error();
                if err.raw_os_error() != Some(libc::EINTR) {
                    return Err(err.into());
                }
            }
        }

        Ok(Self { _file: file })
    }
}

fn replace_empty_device_id(temp_path: &Path, path: &Path) -> std::io::Result<()> {
    std::fs::rename(temp_path, path)
}

#[cfg(test)]
mod context_swap_ownership_tests {
    use super::*;

    /// The swap hook holds the sessions engine and the sessions engine holds
    /// the hook only weakly. A strong hold in either direction would keep the
    /// whole engine graph alive after the core is dropped.
    #[tokio::test]
    async fn dropping_the_core_drops_the_context_swap_hook() {
        let tmp = tempfile::tempdir().unwrap();
        let data = tmp.path().join("data");
        std::fs::create_dir_all(&data).unwrap();
        std::fs::write(data.join("device-id"), "dev-a").unwrap();
        let core = EngineCore::assemble(&data, Arc::new(HarnessRegistry::new()), HarnessId::ClaudeCode, None).unwrap();
        let hook = Arc::downgrade(core._context_swap.as_ref().expect("a live engine owns its swap hook"));
        assert!(hook.upgrade().is_some(), "the core keeps the hook alive");
        core.shutdown().await;
        drop(core);
        // Background tasks release their handles as they unwind.
        for _ in 0..100 {
            if hook.upgrade().is_none() {
                return;
            }
            tokio::time::sleep(std::time::Duration::from_millis(20)).await;
        }
        panic!("the context-swap hook outlived its EngineCore");
    }
}

#[cfg(test)]
#[path = "../../../test_support/isolation.rs"]
mod test_isolation;
