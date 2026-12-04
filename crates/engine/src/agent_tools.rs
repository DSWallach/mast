//! Agent tools (Work Outline Milestone 4): engine-minted per-Run capability
//! tokens and the allow-listed agent RPC surface behind the injected
//! `zeron mcp` server (wire contract: `mast_proto::agent_tools`).
//!
//! - [`AgentTokens`]: when `SessionsEngine` spawns a Run of a Chat in a Space
//!   on a harness that can inject MCP servers, it mints a random token bound
//!   to `(chatId, runId, spaceId, deviceId)`. The [`AgentTokenLease`] lives
//!   exactly as long as the Run's driver task and revokes the token on drop,
//!   whatever path ends the Run. Tokens are memory-only (an engine restart
//!   revokes every token, and the Runs die with it); only a SHA-256 of each
//!   token is kept. An absolute expiry ([`DEFAULT_TOKEN_TTL`]) backs up the
//!   lease; the Run's driver renews it on every heartbeat, so only a hung
//!   driver (one that keeps its lease but stops running) lets it lapse.
//! - [`AgentToolsService`]: `AgentAuthenticate` / `AgentToolCall`. Every call
//!   authenticates by token lookup (plus the Chat row's Space), never by
//!   materializing the outline; the originating Chat is the token's, never a
//!   client-supplied id. Mutations run through
//!   `WorkOutlineService::mutate_as` with `agent_actor(chatId)`, which
//!   enforces the shared agent policy (`authorize_agent`) under the registry
//!   lock, and derive their `operationId` from `(token Chat, idempotencyKey)`,
//!   so a retry with the same key dedupes across Runs and processes.
//!
//! The policy (contract section 8): read the Chat's item and effective
//! instructions; create a child under the Chat's item or a descendant;
//! associate only the calling Chat; set status `active` / `completed` on the
//! Chat's item or a descendant (completing an item with open requests is
//! `openUserActionRequests`, never auto-resolved); create requests on the
//! Chat's item with the Chat as origin; resolve requests the Chat or its own
//! child Chats raised;
//! propose instructions for the item, its parent, or the Space root.
//! Everything else is `unauthorized`.

use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::atomic::{AtomicU16, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError, Weak};
use std::time::{Duration, Instant};

use mast_doc::SessionCommandPayload;
use mast_harness::AgentToolsInjection;
use mast_proto::agent_tools::{self, AgentOrigin, AgentToolCallParams, AgentToolErrorCode, tools};
use mast_proto::work_outline::{derive_id, roles};
use mast_proto::{
    AssignChatToWorkItemParams, ChatDiffTargetSource, CreateUserActionRequestParams,
    CreateWorkItemExternalReferenceParams, CreateWorkItemParams, InstructionProposalOrigin, InstructionProposalTarget, ProposalAction,
    ProposeWorkItemInstructionParams, ResolveUserActionRequestParams, RunRequest, SandboxLevel,
    UpdateWorkItemParams, UserActionRequestOrigin, WorkItemChanges, WorkItemStatus,
    WorkOutlineError, WorkOutlineMutateReply, WorkOutlineMutation, WorkOutlinePlacement,
};
use serde::Deserialize;
use serde_json::{Value, json};
use sha2::{Digest, Sha256};

mod archive;
mod await_background;
pub use await_background::{chat_job_waits, JobWait, clear_awaiting_background, declare_awaiting_background, is_awaiting_background};
mod codespace;
mod approved_build;
mod directive_tools;
mod living_doc_tools;
mod spec_loop_tools;
pub(crate) use codespace::is_codespace_approval_key;
pub(crate) mod command_run;
mod external_run_observed;
pub use command_run::{
    chat_has_running_command, chat_has_running_command_at, track_running_command_for_test,
    track_running_command_since_for_test,
};
mod health;
mod queue_tools;

use self::external_run_observed::ObservedDetail;
use crate::diff_targets::DiffTargetError;
use crate::doc_host::DocHost;
use crate::sessions::SessionsEngine;
use crate::work_outline::WorkOutlineService;
use crate::workspace_host::WorkspaceHost;

struct ExternalReference {
    provider: &'static str,
    reference_type: &'static str,
    external_id: String,
    url: String,
}

fn parse_linear_issue(input: &str) -> Result<ExternalReference, AgentToolError> {
    let input = input.trim();
    let identifier = if let Some(rest) = input.strip_prefix("https://linear.app/") {
        let parts: Vec<_> = rest.split('/').collect();
        let identifier = match parts.as_slice() {
            ["issue", identifier, ..] => *identifier,
            [workspace, "issue", identifier, ..] if !workspace.is_empty() => *identifier,
            _ => return Err(AgentToolError::invalid("invalid Linear issue URL")),
        };
        identifier.split(['?', '#']).next().unwrap_or("")
    } else {
        input
    };
    let valid = identifier.split_once('-').is_some_and(|(team, number)| {
        !team.is_empty()
            && team.chars().all(|c| c.is_ascii_alphanumeric())
            && !number.is_empty()
            && number.chars().all(|c| c.is_ascii_digit())
            && number.parse::<u64>().is_ok_and(|n| n > 0)
    });
    if !valid {
        return Err(AgentToolError::invalid(
            "linearIssue must be an identifier such as ENG-123 or a Linear issue URL",
        ));
    }
    let external_id = identifier.to_ascii_uppercase();
    let url = if input.starts_with("https://linear.app/") {
        input.to_owned()
    } else {
        format!("https://linear.app/issue/{external_id}")
    };
    Ok(ExternalReference {
        provider: mast_proto::linear::LINEAR_PROVIDER,
        reference_type: mast_proto::linear::LINEAR_ISSUE_REFERENCE,
        external_id,
        url,
    })
}

fn parse_linear_project(input: &str) -> Result<ExternalReference, AgentToolError> {
    let input = input.trim();
    let url_path = input.strip_prefix("https://linear.app/").or_else(|| input.strip_prefix("http://linear.app/"));
    let (external_id, url) = if let Some(rest) = url_path {
        let path = rest.split(['?', '#']).next().unwrap_or("");
        let parts: Vec<_> = path.trim_end_matches('/').split('/').collect();
        let slug = match parts.as_slice() {
            [workspace, "project", slug, ..] if !workspace.is_empty() && !slug.is_empty() => *slug,
            ["project", slug, ..] if !slug.is_empty() => *slug,
            _ => return Err(AgentToolError::invalid("invalid Linear project URL")),
        };
        (slug.to_owned(), input.to_owned())
    } else {
        (input.to_owned(), format!("https://linear.app/project/{input}"))
    };
    if external_id.is_empty() || external_id.len() > 200
        || !external_id.bytes().all(|byte| byte.is_ascii_alphanumeric() || byte == b'-' || byte == b'_') {
        return Err(AgentToolError::invalid("linearProject must be a Linear project URL or project id"));
    }
    Ok(ExternalReference { provider: mast_proto::linear::LINEAR_PROVIDER,
        reference_type: mast_proto::linear::LINEAR_PROJECT_REFERENCE, external_id, url })
}

fn parse_pull_request(input: &str) -> Result<ExternalReference, AgentToolError> {
    let input = input.trim();
    let pr = if input.starts_with("https://github.com/") || input.starts_with("http://github.com/") {
        crate::work_outline_pr_links::pull_request_from_url(input)
    } else {
        mast_proto::pr_review_sync::PullRequestRef::parse_external_id(input)
    }.ok_or_else(|| {
            AgentToolError::invalid("pullRequest must be a GitHub PR URL or owner/repo#number")
        })?;
    Ok(ExternalReference {
        provider: mast_proto::pr_review_sync::GITHUB_PROVIDER,
        reference_type: mast_proto::pr_review_sync::GITHUB_PULL_REQUEST_REFERENCE,
        external_id: pr.external_id(),
        url: pr.url,
    })
}

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

// ---------------------------------------------------------------------------
// Errors
// ---------------------------------------------------------------------------

/// A refused agent call: a gate failure ([`AgentToolErrorCode`]) or the
/// underlying Work Outline operation's error, passed through unchanged.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AgentToolError {
    Refused {
        code: AgentToolErrorCode,
        message: String,
    },
    WorkOutline(WorkOutlineError),
    /// A planning artifact tool failure (`artifact/<code>: …`).
    Artifact(mast_proto::ArtifactError),
}

impl AgentToolError {
    pub fn refused(code: AgentToolErrorCode, message: impl Into<String>) -> Self {
        Self::Refused {
            code,
            message: message.into(),
        }
    }

    fn unauthenticated() -> Self {
        Self::refused(
            AgentToolErrorCode::Unauthenticated,
            "this agent's Mast token is missing, unknown, or expired (it is only valid while \
             the Run that received it is running)",
        )
    }

    fn invalid(message: impl Into<String>) -> Self {
        Self::refused(AgentToolErrorCode::Invalid, message)
    }

    pub fn code(&self) -> &'static str {
        match self {
            Self::Refused { code, .. } => code.as_str(),
            Self::WorkOutline(error) => error.code.as_str(),
            Self::Artifact(error) => error.code.as_str(),
        }
    }

    /// `agent-tools/<code>: …` or `work-outline/<code>: …`.
    pub fn to_wire_message(&self) -> String {
        match self {
            Self::Refused { code, message } => agent_tools::error_wire_message(*code, message),
            Self::WorkOutline(error) => error.to_wire_message(),
            Self::Artifact(error) => error.to_wire_message(),
        }
    }
}

impl From<mast_proto::ArtifactError> for AgentToolError {
    fn from(error: mast_proto::ArtifactError) -> Self {
        Self::Artifact(error)
    }
}

impl From<WorkOutlineError> for AgentToolError {
    fn from(error: WorkOutlineError) -> Self {
        Self::WorkOutline(error)
    }
}

impl std::fmt::Display for AgentToolError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.to_wire_message())
    }
}

impl std::error::Error for AgentToolError {}

// ---------------------------------------------------------------------------
// Tokens
// ---------------------------------------------------------------------------

/// What one live token authorizes.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AgentGrant {
    pub chat_id: String,
    pub run_id: String,
    pub space_id: String,
    pub device_id: String,
    /// Absolute backstop; `None` = valid until the Run's lease drops.
    pub expires_at: Option<Instant>,
    /// What [`AgentTokenLease::renew`] extends `expires_at` by.
    pub ttl: Option<Duration>,
}

impl AgentGrant {
    pub fn origin(&self) -> AgentOrigin {
        AgentOrigin {
            chat_id: self.chat_id.clone(),
            run_id: self.run_id.clone(),
            space_id: self.space_id.clone(),
            device_id: self.device_id.clone(),
            admin_space_id: None,
            personal_assistant: false,
            mast_manager_enabled: false,
            manager_scope_item_id: None,
            space_manager_space_id: None,
            catalog_role: None,
        }
    }
}

type TokenKey = [u8; 32];

/// The engine calls an MCP server may run for an agent through `agent_rpc`:
/// the writes of its native tools (`create_chat`, `send_message`,
/// `report_to_parent`, `interrupt_chat`, `respond_to_input`, `archive_chat`).
const AGENT_RPC_METHODS: [&str; 4] = [
    mast_rpc::methods::MUTATE,
    mast_rpc::methods::QUEUE_COMMAND,
    mast_rpc::methods::QUEUE_MESSAGE,
    mast_rpc::methods::REPORT_TO_PARENT,
];

fn token_key(token: &str) -> TokenKey {
    Sha256::digest(token.as_bytes()).into()
}

/// Absolute token lifetime for engine-minted tokens, renewed while the Run's
/// driver is alive (generous: a renewal lands every heartbeat).
pub const DEFAULT_TOKEN_TTL: Duration = Duration::from_secs(24 * 60 * 60);

/// Reads the device's scheduled tasks (id, current name, Space).
pub type ScheduledTaskNames = Arc<dyn Fn() -> Vec<crate::briefing::TaskAlias> + Send + Sync>;

/// The engine's live per-Run tokens (one registry per engine).
#[derive(Default)]
pub struct AgentTokens {
    grants: Mutex<HashMap<TokenKey, AgentGrant>>,
    /// User-granted admin chats (device-local; RPC-written only).
    admin: crate::admin::AdminGrants,
    /// The user-designated personal assistant chat (device-local; RPC-written only).
    personal_assistant: crate::personal_assistant::PersonalAssistantStore,
    /// Per manager chat: whether the turn in flight owes a status revision.
    manager_status: crate::manager_status::StatusTracker,
    pub(crate) pending_handoffs: crate::handoff_roles::PendingHandoffs,
    /// Agent tool calls admitted and not yet finished, per calling chat. A
    /// handed-off chat counts as stopped only when this is zero, since such a
    /// call runs in the engine's handler, apart from the chat's run.
    in_flight: Mutex<HashMap<String, usize>>,
    /// Launches a call prepared that the RPC layer has yet to execute, by
    /// operation id: each keeps its call on the count above until the launch
    /// ends, or until [`PREPARED_LAUNCH_TTL`] passes (abandoned).
    prepared: Mutex<HashMap<String, (std::time::Instant, InFlightCall)>>,
    /// Calls a paired device's MCP server runs itself, admitted here and held
    /// on the count until it releases them: lease id to (taken at, chat, call).
    leases: Mutex<HashMap<String, (std::time::Instant, String, InFlightCall)>>,
    /// Writes sent to a paired device whose answer is not in yet. Each is on its
    /// chat's count until the peer answers for it, across restarts.
    peer_calls: std::sync::OnceLock<Arc<crate::peer_call::PeerCallStore>>,
}

/// How long an admitted lease holds its chat's count if its MCP server never
/// releases it (the server died with its run). A mutation that outlives this is
/// no longer fenced; a dead server delays the successor by at most this long.
const LEASE_TTL: Duration = Duration::from_secs(2 * 60);

/// How long a prepared launch holds its calling chat's count when it is never
/// executed. The RPC layer executes it right after preparing it.
const PREPARED_LAUNCH_TTL: Duration = Duration::from_secs(30);

/// One admitted agent tool call; dropping it (the call ended, or was refused)
/// takes it off the count.
pub(crate) struct InFlightCall {
    tokens: Arc<AgentTokens>,
    chat: String,
}

impl Drop for InFlightCall {
    fn drop(&mut self) {
        let mut calls = lock(&self.tokens.in_flight);
        if let Some(count) = calls.get_mut(&self.chat) {
            *count -= 1;
            if *count == 0 {
                calls.remove(&self.chat);
            }
        }
    }
}

impl AgentTokens {
    /// The doc debt ledger, for integration tests that need to owe a document.
    #[cfg(debug_assertions)]
    #[doc(hidden)]
    pub fn test_living_docs(&self) -> Option<Arc<crate::living_docs::LivingDocStore>> {
        self.pending_handoffs.living_docs()
    }

    pub fn new() -> Arc<Self> {
        Arc::new(Self::default())
    }

    /// Count one tool call of `chat` until the returned guard drops.
    pub(crate) fn begin_call(self: &Arc<Self>, chat: &str) -> InFlightCall {
        *lock(&self.in_flight).entry(chat.to_owned()).or_insert(0) += 1;
        InFlightCall { tokens: self.clone(), chat: chat.to_owned() }
    }

    /// How many tool calls of `chat` are running right now, counting launches
    /// a call prepared and nobody has executed or abandoned yet.
    pub fn calls_in_flight(&self, chat: &str) -> usize {
        // Abandoned launches drop off the count here (their guards release it).
        lock(&self.prepared).retain(|_, (prepared_at, _)| prepared_at.elapsed() < PREPARED_LAUNCH_TTL);
        lock(&self.leases).retain(|_, (taken_at, _, _)| taken_at.elapsed() < LEASE_TTL);
        let recorded = self.peer_calls.get().map_or(0, |store| store.count(chat));
        lock(&self.in_flight).get(chat).copied().unwrap_or(0) + recorded
    }

    #[doc(hidden)]
    pub fn peer_call_store_for_test(&self) -> Option<Arc<crate::peer_call::PeerCallStore>> {
        self.peer_calls.get().cloned()
    }

    /// The record of unresolved peer writes, opened from `data_dir` the first time.
    pub(crate) fn peer_call_store(&self, data_dir: &std::path::Path) -> std::io::Result<Arc<crate::peer_call::PeerCallStore>> {
        if let Some(store) = self.peer_calls.get() {
            return Ok(store.clone());
        }
        let opened = crate::peer_call::PeerCallStore::open(data_dir)?;
        Ok(self.peer_calls.get_or_init(|| opened).clone())
    }

    /// Admit one call that runs outside the engine and hold it on `chat`'s
    /// count; the returned id releases it.
    pub(crate) fn begin_lease(self: &Arc<Self>, chat: &str, call: InFlightCall) -> String {
        let id = uuid::Uuid::new_v4().simple().to_string();
        lock(&self.leases).insert(id.clone(), (std::time::Instant::now(), chat.to_owned(), call));
        id
    }

    /// Release a lease of `chat`; a lease of another chat is left alone.
    pub(crate) fn end_lease(&self, chat: &str, id: &str) {
        let mut leases = lock(&self.leases);
        if leases.get(id).is_some_and(|(_, owner, _)| owner == chat) {
            leases.remove(id);
        }
    }

    /// Keep `chat`'s call on the count for the launch `key` (its operation id)
    /// that the RPC layer is about to execute.
    pub(crate) fn hold_prepared(&self, key: &str, call: InFlightCall) {
        lock(&self.prepared).insert(key.to_owned(), (std::time::Instant::now(), call));
    }

    /// The launch `key` was executed (or failed): its call leaves the count.
    pub(crate) fn release_prepared(&self, key: &str) {
        lock(&self.prepared).remove(key);
    }

    /// The admin grant store (shared by every RPC surface of this engine).
    pub fn admin(&self) -> &crate::admin::AdminGrants {
        &self.admin
    }

    pub fn personal_assistant(&self) -> &crate::personal_assistant::PersonalAssistantStore {
        &self.personal_assistant
    }

    pub fn manager_status(&self) -> &crate::manager_status::StatusTracker {
        &self.manager_status
    }

    /// Mint a token for one Run. Valid until the returned lease drops or
    /// [`DEFAULT_TOKEN_TTL`] passes without a [`AgentTokenLease::renew`].
    pub fn mint(
        self: &Arc<Self>,
        chat_id: &str,
        run_id: &str,
        space_id: &str,
        device_id: &str,
    ) -> AgentTokenLease {
        self.mint_with_ttl(
            chat_id,
            run_id,
            space_id,
            device_id,
            Some(DEFAULT_TOKEN_TTL),
        )
    }

    /// [`Self::mint`] with an absolute expiry as well.
    pub fn mint_with_ttl(
        self: &Arc<Self>,
        chat_id: &str,
        run_id: &str,
        space_id: &str,
        device_id: &str,
        ttl: Option<Duration>,
    ) -> AgentTokenLease {
        // Two v4 UUIDs: 244 random bits from the OS generator.
        let token = format!(
            "zat_{}{}",
            uuid::Uuid::new_v4().simple(),
            uuid::Uuid::new_v4().simple()
        );
        let key = token_key(&token);
        lock(&self.grants).insert(
            key,
            AgentGrant {
                chat_id: chat_id.to_owned(),
                run_id: run_id.to_owned(),
                space_id: space_id.to_owned(),
                device_id: device_id.to_owned(),
                expires_at: ttl.map(|ttl| Instant::now() + ttl),
                ttl,
            },
        );
        AgentTokenLease {
            tokens: Arc::downgrade(self),
            key,
            token,
        }
    }

    /// The grant of a live token. Unknown, revoked, and expired tokens (an
    /// expired one is dropped here) are `unauthenticated`.
    pub fn authenticate(&self, token: &str) -> Result<AgentGrant, AgentToolError> {
        let token = token.trim();
        if token.is_empty() {
            return Err(AgentToolError::unauthenticated());
        }
        let key = token_key(token);
        let mut grants = lock(&self.grants);
        let grant = grants
            .get(&key)
            .cloned()
            .ok_or_else(AgentToolError::unauthenticated)?;
        if grant.expires_at.is_some_and(|at| Instant::now() >= at) {
            grants.remove(&key);
            return Err(AgentToolError::unauthenticated());
        }
        Ok(grant)
    }

    /// Number of live tokens (diagnostics and tests).
    pub fn live_count(&self) -> usize {
        lock(&self.grants).len()
    }

    fn revoke(&self, key: &TokenKey) {
        lock(&self.grants).remove(key);
    }

    fn renew(&self, key: &TokenKey) {
        let mut grants = lock(&self.grants);
        if let Some(grant) = grants.get_mut(key)
            && let (Some(ttl), Some(at)) = (grant.ttl, grant.expires_at)
            // An expired token stays expired (authenticate drops it).
            && Instant::now() < at
        {
            grant.expires_at = Some(Instant::now() + ttl);
        }
    }
}

/// Owns one token for one Run; dropping it revokes the token.
pub struct AgentTokenLease {
    tokens: Weak<AgentTokens>,
    key: TokenKey,
    token: String,
}

impl AgentTokenLease {
    /// The secret handed to the Run's MCP server. Never log it.
    pub fn token(&self) -> &str {
        &self.token
    }

    /// Push the absolute expiry out by the token's TTL (the Run's driver
    /// calls this on every heartbeat). A lapsed token is not revived.
    pub fn renew(&self) {
        if let Some(tokens) = self.tokens.upgrade() {
            tokens.renew(&self.key);
        }
    }
}

impl std::fmt::Debug for AgentTokenLease {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("AgentTokenLease(..)")
    }
}

impl Drop for AgentTokenLease {
    fn drop(&mut self) {
        if let Some(tokens) = self.tokens.upgrade() {
            tokens.revoke(&self.key);
        }
    }
}

// ---------------------------------------------------------------------------
// Injection
// ---------------------------------------------------------------------------

/// The loopback IPC port this process's engine actually bound (0 = none).
static BOUND_IPC_PORT: AtomicU16 = AtomicU16::new(0);

/// Record the port `serve_ipc` bound, so injected servers dial this engine
/// rather than whatever `MAST_IPC_PORT` / the default names. One engine
/// serves IPC per process; the latest bind wins.
pub fn note_bound_ipc_port(port: u16) {
    BOUND_IPC_PORT.store(port, Ordering::Relaxed);
}

/// The port recorded by [`note_bound_ipc_port`], if any.
pub fn bound_ipc_port() -> Option<u16> {
    match BOUND_IPC_PORT.load(Ordering::Relaxed) {
        0 => None,
        port => Some(port),
    }
}

/// How a Run reaches this engine's agent surface: the `mast mcp` command
/// and the loopback IPC port it dials.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AgentToolsLaunch {
    pub command: PathBuf,
    pub args: Vec<String>,
    /// `None`: the port this process's engine bound ([`bound_ipc_port`]),
    /// read at injection time.
    pub ipc_port: Option<u16>,
}

impl AgentToolsLaunch {
    /// The running `mast` binary's `mcp` subcommand, dialing the IPC port
    /// the engine actually bound. `None` when the executable path is unknown.
    pub fn from_current_exe() -> Option<Self> {
        let command = std::env::current_exe().ok()?;
        let mast = command.with_file_name("mast");
        let command = if command.file_name().is_some_and(|name| name == "zeron") && mast.is_file() {
            mast
        } else {
            command
        };
        Some(Self {
            command,
            args: vec!["mcp".into()],
            ipc_port: None,
        })
    }

    /// The injection for one Run holding `token`; `None` when this engine
    /// serves no IPC port (the server would reach another engine, or none).
    pub fn injection(&self, token: &str) -> Option<AgentToolsInjection> {
        let ipc_port = self.ipc_port.or_else(bound_ipc_port)?;
        Some(AgentToolsInjection {
            claude_worker_setting_sources: None,
            tool_policy: None,
            autonomous_leaf: false,
            keep_user_mast_servers: false,
            server_name: agent_tools::SERVER_NAME.into(),
            command: self.command.clone(),
            args: self.args.clone(),
            env: [
                (agent_tools::TOKEN_ENV.to_owned(), token.to_owned()),
                (agent_tools::IPC_PORT_ENV.to_owned(), ipc_port.to_string()),
            ]
            .into_iter()
            .collect(),
        })
    }

    pub(crate) fn injection_for_harness(
        &self,
        token: &str,
        harness: mast_proto::HarnessId,
        autonomous: bool,
    ) -> Option<AgentToolsInjection> {
        let mut injection = self.injection(token)?;
        injection.configure_catalog(harness, autonomous);
        Some(injection)
    }
}

// ---------------------------------------------------------------------------
// Service
// ---------------------------------------------------------------------------

pub(crate) fn assigned_catalog_role(spec: Option<&mast_proto::WorkItemTaskSpec>) -> Option<mast_proto::AgentRoleProfile> {
    use mast_proto::{AgentRoleProfile, TaskRole};

    let spec = spec.filter(|spec| spec.required_report)?;
    match spec.task_class.role {
        TaskRole::Implementer | TaskRole::TestAuthor | TaskRole::DocWriter => Some(AgentRoleProfile::Worker),
        TaskRole::Reviewer | TaskRole::SpecAuditor => Some(AgentRoleProfile::Verifier),
        TaskRole::LeadIntegrator | TaskRole::ArchitectPlanner => None,
    }
}

/// Whether a stored launch role is a review: such a chat reads the Verifier catalog.
pub(crate) fn is_review_launch_role(stored: Option<&str>) -> bool {
    matches!(stored, Some("reviewer" | "verifier"))
}

/// A review stamp wins even on a Worker's item. A Worker stamp fills in for an
/// absent spec, while a present spec continues to govern non-review launches.
pub(crate) fn narrowed_catalog_role(
    stored: Option<&str>,
    spec: Option<&mast_proto::WorkItemTaskSpec>,
) -> Option<mast_proto::AgentRoleProfile> {
    use mast_proto::AgentRoleProfile::{Verifier, Worker};

    if is_review_launch_role(stored) {
        Some(Verifier)
    } else if stored == Some("worker") && spec.is_none() {
        Some(Worker)
    } else {
        assigned_catalog_role(spec)
    }
}

/// Arguments every mutating tool shares.
#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct KeyArgs {
    #[serde(default)]
    idempotency_key: Option<String>,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct ReportFrictionArgs {
    kind: mast_proto::FrictionKind,
    summary: String,
    what_happened: String,
    workaround: Option<String>,
    suggestion: Option<String>,
    approval: Option<mast_proto::FrictionApproval>,
    severity: Option<mast_proto::FrictionSeverity>,
    #[serde(default)]
    links: Vec<mast_proto::RequestLink>,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct ListFrictionArgs {
    scope: Option<String>,
    kind: Option<mast_proto::FrictionKind>,
    status: Option<mast_proto::FrictionStatus>,
    since: Option<i64>,
    limit: Option<usize>,
    #[serde(default)]
    full: bool,
}

/// Default page and text cap for `list_friction`; `full: true` lifts the text
/// cap and returns occurrence history, `limit` still bounds the page.
const FRICTION_DEFAULT_LIMIT: usize = 25;
const FRICTION_TEXT_CAP: usize = 300;

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct BindWorktreeArgs {
    #[serde(default)]
    path: Option<String>,
}

#[derive(Debug, Deserialize, serde::Serialize)]
#[serde(rename_all = "camelCase")]
struct CreateChildArgs {
    title: String,
    #[serde(default)]
    description: Option<String>,
    /// Default: the Chat's own item.
    #[serde(default)]
    parent_work_item_id: Option<String>,
    /// `pending` (default) or `active`.
    #[serde(default)]
    status: Option<String>,
    #[serde(default)]
    placement: Option<WorkOutlinePlacement>,
    #[serde(default)]
    linear_issue: Option<String>,
    // A launch preflight, not part of the work item's contents or identity.
    #[serde(skip_serializing)]
    read_only_worker: Option<ReadOnlyWorkerPreflight>,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct ReadOnlyWorkerPreflight {
    harness: mast_proto::HarnessId,
    use_manager_default: bool,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct LinkArgs {
    work_item_id: String,
    linear_issue: Option<String>,
    linear_project: Option<String>,
    pull_request: Option<String>,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct ExternalRunUpsertArgs {
    work_item_id: Option<String>,
    run_tag: String,
    kind: Option<String>,
    codespace_name: Option<String>,
    display_name: Option<String>,
    provider: Option<String>,
    session_id: Option<String>,
    branch: Option<String>,
    owner_chat_id: Option<String>,
    expected_alive: Option<bool>,
    outcome: Option<String>,
    #[serde(default)]
    reopen: bool,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct ExternalRunListArgs {
    work_item_id: Option<String>,
    #[serde(default)]
    include_ended: bool,
    /// `false` leaves observed state out; `"full"` adds detail.
    observed: Option<Value>,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct AssociateArgs {
    work_item_id: String,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct SetStatusArgs {
    /// Default: the Chat's own item.
    #[serde(default)]
    work_item_id: Option<String>,
    #[serde(default)]
    status: Option<String>,
    #[serde(default)]
    waiting_until: mast_proto::FieldPatch<i64>,
    #[serde(default)]
    waiting_reason: mast_proto::FieldPatch<String>,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct CreateUserActionRequestArgs {
    #[serde(default)]
    options: Vec<mast_proto::work_outline_user_actions::RequestOption>,
    #[serde(default)]
    links: Vec<mast_proto::RequestLink>,
    #[serde(default)]
    facts: Vec<mast_proto::RequestFact>,
    request: String,
    #[serde(default)]
    kind: Option<mast_proto::work_outline_user_actions::UserActionKind>,
    #[serde(default)]
    priority: Option<mast_proto::work_outline_user_actions::UserActionPriority>,
    #[serde(default)]
    detail: Option<String>,
    #[serde(default)]
    dedupe_key: Option<String>,
    #[serde(default)]
    message_id: Option<String>,
    #[serde(default)]
    tool_call_id: Option<String>,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct ResolveUserActionRequestArgs {
    #[serde(default)]
    outcome: Option<String>,
    user_action_request_id: String,
    #[serde(default)]
    resolution: Option<String>,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct AnswerUserActionRequestArgs {
    request_id: String,
    user_message_id: String,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct ProposeInstructionArgs {
    /// `item` (default), `parent`, or `spaceRoot`.
    #[serde(default)]
    target: Option<String>,
    #[serde(default)]
    container_work_item_id: Option<String>,
    #[serde(default)]
    rule_node_id: Option<String>,
    #[serde(default)]
    rule_node_path: Vec<String>,
    /// Required for `add` and `edit`.
    #[serde(default)]
    text: String,
    /// `add` (default), `edit`, or `remove`.
    #[serde(default)]
    action: Option<String>,
    /// Required for `edit` and `remove`.
    #[serde(default)]
    instruction_id: Option<String>,
    #[serde(default)]
    rationale: Option<String>,
    #[serde(default)]
    message_id: Option<String>,
    #[serde(default)]
    tool_call_id: Option<String>,
    /// A pending proposal this one replaces.
    #[serde(default)]
    supersedes_proposal_id: Option<String>,
}

/// Only the prompt and attachments come from the caller; every other Run
/// setting is the child Chat's own (rebuilt engine-side).
#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct QueueChildTurnArgs {
    chat_id: String,
    prompt: String,
    #[serde(default)]
    attachments: Vec<String>,
}

/// `work_outline_read_subtree` arguments.
#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct ReadSubtreeArgs {
    /// Default: the Chat's own item.
    #[serde(default)]
    work_item_id: Option<String>,
    /// Levels of descendants below the item (default 4, at most 8).
    #[serde(default)]
    max_depth: Option<u32>,
    #[serde(default)]
    include_archived: bool,
    #[serde(default)]
    include_completed: bool,
    #[serde(default)]
    include_launch_chat_ids: bool,
}

/// The engine-internal `chat_launch_child_for_item` arguments: the work item
/// the child is started for, its first prompt, and its config. The MCP
/// server fills the config in from the caller's (sandbox capped); the engine
/// re-checks the caps.
#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct LaunchChildArgs {
    work_item_id: String,
    prompt: String,
    #[serde(default)]
    config: Option<mast_proto::ChatConfig>,
    /// The managed account the child must run on; authorized by the engine
    /// against the caller's own pin for the child's harness.
    #[serde(default)]
    account_id: Option<String>,
    /// The MCP layer always fills `config` in; these say the caller named no
    /// harness or model, so a Manager's worker default can apply.
    #[serde(default)]
    harness_omitted: bool,
    #[serde(default)]
    model_omitted: bool,
    #[serde(default)]
    sandbox_requested: bool,
    #[serde(default)]
    auto_approve_requested: bool,
    /// An explicit separate (reviewer or parallel) assignment: skip the
    /// continuation of the item's existing worker.
    #[serde(default)]
    separate: bool,
    /// Only `lead` is accepted: a Manager starts a Lead of the item.
    #[serde(default)]
    standing_role: Option<mast_proto::StandingRoleKind>,
    /// Only `reviewer` or `verifier` is accepted: a review that reads the Verifier catalog.
    #[serde(default)]
    launch_role: Option<mast_proto::LaunchRole>,
}

/// The engine-internal `chat_launch_peer_lead` arguments.
#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct LaunchPeerLeadArgs {
    work_item_id: String,
    /// The saved paired device's name.
    peer: String,
    /// A Space on that device.
    space_id: String,
    config: mast_proto::ChatConfig,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct FinalHandbackArgs {
    expected_generation: String,
    report: String,
    #[serde(default)]
    keep_chat: bool,
}

/// Most items one `work_outline_read_subtree` call returns.
const MAX_SUBTREE_ITEMS: usize = 300;
/// Deepest `maxDepth` of `work_outline_read_subtree` (default 4).
const MAX_SUBTREE_DEPTH: u32 = 8;
const DEFAULT_SUBTREE_DEPTH: u32 = 4;
/// Most Chats / open requests listed per item in a subtree read.
const MAX_SUBTREE_ITEM_ROWS: usize = 25;
/// Longest `detail` a subtree read returns per request.
const MAX_SUBTREE_DETAIL_CHARS: usize = 1000;

fn sandbox_rank(level: SandboxLevel) -> u8 {
    match level {
        SandboxLevel::ReadOnly => 0,
        SandboxLevel::WorkspaceWrite => 1,
        SandboxLevel::DangerFullAccess => 2,
    }
}

/// A sandbox's reach once approval is counted: Auto runs full access unless
/// the chat is read-only.
fn effective_rank(level: SandboxLevel, auto_approve: bool) -> u8 {
    if auto_approve && level != SandboxLevel::ReadOnly {
        sandbox_rank(SandboxLevel::DangerFullAccess)
    } else {
        sandbox_rank(level)
    }
}

/// The config of a worker a Manager starts: the resolved Worker default
/// (`worker_default`, see [`mast_proto::resolve`]) fills in what the Manager
/// left unsaid. A caller that named neither harness
/// nor model gets the default harness and model; one that named only the
/// harness gets the default model when it is the default harness. An explicit
/// model is always kept. With no config at all the worker takes the default
/// harness and model, capped at the Manager's own stored sandbox and
/// inheriting its Auto and Rules modes, so it passes [`check_child_config`].
fn manager_worker_config(
    caller: Option<&mast_proto::ChatConfig>,
    worker_default: Option<mast_proto::StandingRoleModel>,
    config: Option<mast_proto::ChatConfig>,
    harness_omitted: bool,
    model_omitted: bool,
) -> Option<mast_proto::ChatConfig> {
    let default = worker_default.unwrap_or_else(mast_proto::default_manager_worker_model);
    let default_harness: Option<mast_proto::HarnessId> =
        serde_json::from_value(Value::String(default.harness.clone())).ok();
    match config {
        Some(mut config) => {
            let model_empty = config.model.as_deref().is_none_or(|m| m.trim().is_empty());
            if let Some(harness) = default_harness {
                if harness_omitted && model_omitted {
                    config.harness = harness;
                    config.model = default.model;
                } else if (model_omitted || model_empty) && config.harness == harness {
                    config.model = default.model;
                }
            }
            Some(config)
        }
        None => Some(mast_proto::ChatConfig {
            harness: default_harness?,
            model: default.model,
            reasoning: None,
            model_options: Default::default(),
            sandbox: caller.map_or(SandboxLevel::WorkspaceWrite, |c| c.sandbox),
            auto_approve: caller.is_some_and(|c| c.auto_approve),
            approval_rules: caller.is_some_and(|c| c.approval_rules),
        }),
    }
}

/// The role the child launches as, as the launch itself resolves it
/// ([`crate::model_defaults::launch_role`] with a parent): a standing role's
/// own, else the role the caller named, else a worker.
fn child_role(args: &LaunchChildArgs) -> mast_proto::LaunchRole {
    if let Some(kind) = args.standing_role {
        return mast_proto::LaunchRole::of_standing_role(kind);
    }
    match args.launch_role {
        Some(mast_proto::LaunchRole::Unknown) | None => mast_proto::LaunchRole::Worker,
        Some(role) => role,
    }
}

/// The child's own role default model ([`child_role`]), with the item's,
/// project's and Space's layers as the launch itself reads them.
fn child_default_model(
    snapshot: &mast_proto::WorkOutlineSnapshot,
    args: &LaunchChildArgs,
) -> Option<mast_proto::StandingRoleModel> {
    mast_proto::resolve_layers(
        &crate::model_defaults::role_layers(snapshot, &args.work_item_id, child_role(args), true),
        &mast_proto::ExplicitChoice::default(),
    )
    .model
    .value
}

/// The config of a child any caller but a Manager starts (D-107: every role
/// launches on its defaults). The MCP server fills a config with the local
/// default harness, and with the local default model when the caller named a
/// window, so neither counts as a choice: an omitted model is dropped for the
/// launch to resolve, and the child's own role default ([`child_role`]: a
/// sub-Lead's Lead default, a verifier's Verifier default, else the Worker's)
/// fills the harness and model as it does for a Manager's workers. With no role default configured the launch fills the built-in
/// worker model. What the caller named is kept.
fn lead_worker_config(
    snapshot: &mast_proto::WorkOutlineSnapshot,
    args: &LaunchChildArgs,
    caller: Option<&mast_proto::ChatConfig>,
) -> Option<mast_proto::ChatConfig> {
    let mut config = args.config.clone();
    if args.model_omitted
        && let Some(config) = config.as_mut()
    {
        config.model = None;
    }
    match child_default_model(snapshot, args) {
        Some(default) => manager_worker_config(caller, Some(default), config, args.harness_omitted, args.model_omitted),
        None => config,
    }
}

fn check_child_auto_approve(
    parent: Option<&mast_proto::ChatConfig>,
    requested: bool,
) -> Result<(), AgentToolError> {
    if requested && !parent.is_some_and(|config| config.auto_approve) {
        return Err(AgentToolError::refused(
            AgentToolErrorCode::Forbidden,
            "autoApprove refused: a child chat can only be Auto when the calling chat is on \
             Auto (never wider than its parent)",
        ));
    }
    Ok(())
}

/// The widest effective sandbox rank a child of `parent` may have. A
/// read-only Lead's cap is plain workspace-write: its own Auto does not lift
/// it to full access.
fn child_cap_rank(parent: Option<&mast_proto::ChatConfig>, parent_is_lead: bool) -> u8 {
    let parent_auto = parent.is_some_and(|c| c.auto_approve);
    match parent {
        Some(c) if parent_is_lead && c.sandbox == SandboxLevel::ReadOnly => sandbox_rank(SandboxLevel::WorkspaceWrite),
        Some(c) => effective_rank(c.sandbox, parent_auto),
        None => effective_rank(SandboxLevel::WorkspaceWrite, parent_auto),
    }
}

/// A Reviewer's or Verifier's config under `parent`
/// ([`narrow_check_role_run`]). It is never wider than the request, nor than
/// the parent allows its children.
pub(crate) fn narrow_check_role_config(
    kind: mast_proto::StandingRoleKind,
    config: &mast_proto::ChatConfig,
    parent: Option<&mast_proto::ChatConfig>,
    parent_is_lead: bool,
) -> mast_proto::ChatConfig {
    let mut narrowed = config.clone();
    (narrowed.sandbox, narrowed.auto_approve) =
        narrow_check_role_run(kind, config.sandbox, config.auto_approve, parent, parent_is_lead);
    narrowed
}

/// The sandbox and Auto a check role asking for `sandbox` (on Auto if
/// `auto_approve`) runs with under `parent`, the parent's child cap
/// ([`check_child_config`]) applied to the request with Auto resolved:
/// - a Reviewer runs at most workspace-write (its role forbids commits) and
///   never on Auto;
/// - a Verifier has no fixed ceiling, since it builds, and keeps Auto only
///   when the parent itself runs on Auto and the result still fits the cap.
///   Under a read-only parent it runs read-only and cannot build.
///
/// Once Auto is dropped, the result is never wider than the sandbox asked
/// for; a narrower request, such as read-only, is never widened.
pub(crate) fn narrow_check_role_run(
    kind: mast_proto::StandingRoleKind,
    sandbox: SandboxLevel,
    auto_approve: bool,
    parent: Option<&mast_proto::ChatConfig>,
    parent_is_lead: bool,
) -> (SandboxLevel, bool) {
    let cap = child_cap_rank(parent, parent_is_lead);
    let mut rank = effective_rank(sandbox, auto_approve).min(cap);
    if kind == mast_proto::StandingRoleKind::Reviewer {
        rank = rank.min(sandbox_rank(SandboxLevel::WorkspaceWrite));
    } else if auto_approve && parent.is_some_and(|config| config.auto_approve) {
        // Auto counts as full access unless read-only: keep it only where
        // that still fits the cap, on the sandbox asked for.
        let kept = if rank == 0 { SandboxLevel::ReadOnly } else { sandbox };
        if effective_rank(kept, true) <= cap {
            return (kept, true);
        }
    }
    // Auto is dropped: never wider than the sandbox asked for, either.
    let rank = rank.min(sandbox_rank(sandbox));
    let level = match rank {
        0 => SandboxLevel::ReadOnly,
        1 => SandboxLevel::WorkspaceWrite,
        _ => SandboxLevel::DangerFullAccess,
    };
    (level, false)
}

/// A child chat's config may never be wider than its parent's. Auto (full
/// access, never asks) needs an Auto parent; it forces full access in the
/// Codex harness (read-only is never widened), so an Auto child counts as
/// full access in the sandbox cap.
///
/// A Lead's runs are read-only at dispatch, so its stored sandbox (never
/// wider than the Manager's) is the cap for its workers. One exemption: a
/// Lead whose stored sandbox is itself read-only (as older builds stored
/// every Lead) may still start children up to workspace-write whatever
/// harness they run on (Antigravity cannot enforce read-only at all). Auto
/// and Rules are still never wider than the Lead's.
fn check_child_config(
    parent: Option<&mast_proto::ChatConfig>,
    child: &mast_proto::ChatConfig,
    parent_is_lead: bool,
) -> Result<(), AgentToolError> {
    let parent_auto = parent.is_some_and(|c| c.auto_approve);
    let cap_rank = child_cap_rank(parent, parent_is_lead);
    check_child_auto_approve(parent, child.auto_approve)?;
    let parent_rules = parent.is_some_and(|c| c.approval_rules);
    if child.approval_rules && !child.auto_approve && !parent_auto && !parent_rules {
        return Err(AgentToolError::refused(
            AgentToolErrorCode::Forbidden,
            "approvalRules refused: a child chat can only use Rules when the calling chat is on \
             Rules or Auto (never wider than its parent)",
        ));
    }
    if effective_rank(child.sandbox, child.auto_approve) > cap_rank {
        return Err(AgentToolError::refused(
            AgentToolErrorCode::Forbidden,
            "a child chat can never have a wider sandbox than its parent (only a Lead's workers may exceed their read-only parent, up to workspace-write)",
        ));
    }
    Ok(())
}

/// Whether `target` is `root` or one of its effective descendants.
fn in_subtree(snapshot: &mast_proto::WorkOutlineSnapshot, root: &str, target: &str) -> bool {
    let mut cursor = Some(target.to_owned());
    let mut steps = 0usize;
    while let Some(id) = cursor {
        if id == root {
            return true;
        }
        steps += 1;
        if steps > snapshot.items.len() {
            return false;
        }
        cursor = snapshot
            .item(&id)
            .and_then(|item| item.parent_work_item_id.clone());
    }
    false
}

/// The agent scope of a Chat on `root`: its item's subtree, widened to the
/// nearest project at or above it ("project scope", contract amendment).
fn in_agent_scope(snapshot: &mast_proto::WorkOutlineSnapshot, root: &str, target: &str) -> bool {
    in_subtree(snapshot, root, target)
        || snapshot
            .project_root(root)
            .is_some_and(|project| snapshot.is_within(&project.id, target))
}

fn resolve_id<'a>(id: &str, ids: impl Iterator<Item = &'a str>, kind: &str) -> Result<String, AgentToolError> {
    let id = id.trim();
    let ids: Vec<_> = ids.collect();
    if ids.contains(&id) { return Ok(id.to_owned()); }
    if id.chars().count() < 6 { return Err(AgentToolError::invalid(format!("{kind} id prefix must be at least 6 characters"))); }
    let matches: Vec<_> = ids.into_iter().filter(|candidate| candidate.starts_with(id)).collect();
    match matches.as_slice() {
        [matched] => Ok((*matched).to_owned()),
        [] => Err(AgentToolError::invalid(format!("{kind} not found"))),
        _ => Err(AgentToolError::invalid(format!("ambiguous: matches {}", matches.join(", ")))),
    }
}

/// What each Required Action link target may name (friction C52).
const REQUEST_LINK_TARGET_RULES: &str = "artifact: one in your scope, or any on a paired device; \
    chat: one in your scope, or any on a paired device; file: a path inside your workspace, or an \
    existing absolute path on this device outside other users' home folders; diff: a branch; pr: \
    a GitHub pull request or GitLab merge request https URL; url: https, mast://chat/<id>, \
    mast://open/chat/<id> or mast-artifact:<id>";

/// A `url` link into Mast itself: a chat (`mast://chat/<id>`,
/// `mast://open/chat/<id>`) or an artifact (`mast-artifact:<id>`), on this
/// device or a paired one.
fn is_mast_link(url: &str) -> bool {
    if mast_proto::session_link::parse_session_link(url).is_some() {
        return true;
    }
    let id = url
        .strip_prefix("mast://open/chat/")
        .or_else(|| url.strip_prefix("mast-artifact:"))
        .map(|rest| rest.split(['?', '#']).next().unwrap_or_default());
    id.is_some_and(|id| {
        !id.is_empty()
            && id
                .chars()
                .all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.' | '~' | '%'))
    })
}

/// A `file` link outside the chat's workspace: an absolute path that exists
/// on this device and is not inside another user's home folder (a log under
/// /tmp, a skill under the user's own home).
fn outside_workspace_file_link(path: &std::path::Path) -> bool {
    if !path.is_absolute() {
        return false;
    }
    let Ok(resolved) = path.canonicalize() else {
        return false;
    };
    let home = crate::repos::home_dir();
    let home = home.canonicalize().unwrap_or(home);
    not_another_users_home(&resolved, &home)
}

/// False when `path` lies under a sibling of `home` (another user's home
/// folder in /home or /Users); true otherwise.
fn not_another_users_home(path: &std::path::Path, home: &std::path::Path) -> bool {
    // Only a real home directory has user siblings; a temporary HOME's parent does not.
    const HOMES: [&str; 3] = ["/home", "/Users", "/var/home"];
    match home.parent() {
        Some(homes)
            if HOMES.iter().any(|h| homes == std::path::Path::new(h)) && path.starts_with(homes) =>
        {
            path.starts_with(home)
        }
        _ => true,
    }
}

/// How a Chat with no work item finds one (friction C26).
const UNASSOCIATED_WAY_OUT: &str = "Find an item id with list_projects (each Space lists its \
    projects' workItemId and workerDestinationItemId) or work_outline_read_current, then call \
    work_outline_associate_current_chat with it. work_outline_read_subtree, work_outline_health \
    and work_item_external_run_list read any item of this Space by explicit workItemId without \
    an association.";

/// Most attachments a child's first Turn may carry.
const MAX_CHILD_ATTACHMENTS: usize = 16;
/// Longest `read_current` waits for a Linear issue that is not cached.
const LINEAR_READ_TIMEOUT: Duration = Duration::from_secs(8);

fn parse_args<T: serde::de::DeserializeOwned>(arguments: &Value) -> Result<T, AgentToolError> {
    let arguments = if arguments.is_null() {
        json!({})
    } else {
        arguments.clone()
    };
    serde_json::from_value(arguments)
        .map_err(|e| AgentToolError::invalid(format!("invalid arguments: {e}")))
}

/// The authenticated caller. Holds no outline: reads that need one build it
/// themselves (only `read_current` materializes a snapshot).
struct CallContext<'a> {
    grant: AgentGrant,
    workspace: &'a WorkspaceHost,
    /// The Space this chat administers right now (a live user grant, or the
    /// Space Manager role it holds, on this call), else `None`.
    admin_space: Option<String>,
    /// The Space whose Space Manager this chat is on this call, when that
    /// (not a user grant) is where `admin_space` came from. Its runs and the
    /// workers it starts are read-only, and its bulk changes follow the
    /// role's confirmation setting.
    space_manager_space: Option<String>,
    /// The chat is the user's personal assistant on this call: its chat
    /// tools reach every Space.
    personal_assistant: bool,
    /// The project item whose subtree this chat manages on this call (it
    /// holds a manager role right now), else `None`.
    manager_scope: Option<String>,
    /// The item whose subtree this chat's Manager, Lead or Coordinator role
    /// reaches with the chat tools on this call, else `None`. Never a
    /// project Manager's powers: builds, admin batches and the queue read
    /// `manager_scope` only.
    role_scope: Option<String>,
    /// The chat's title, for attribution.
    chat_title: String,
    chat_has_parent: bool,
    /// The Manager status revision the call being run inserted, if it did.
    publish_receipt: std::cell::Cell<Option<u32>>,
    admin_committed: std::cell::Cell<bool>,
    /// Keeps the call on the chat's in-flight count while it runs.
    in_flight: Option<InFlightCall>,
}

impl CallContext<'_> {
    /// The work item the calling Chat is associated with (the same lookup
    /// the shared agent policy uses), if any.
    fn current_item_id(&self) -> Option<String> {
        self.workspace
            .chat_assigned_work_item(&self.grant.chat_id, &self.grant.space_id)
    }

    /// The Chat's item, or `unauthorized` naming what the agent tried and
    /// the way out.
    fn require_item(&self, what: &str) -> Result<String, AgentToolError> {
        self.current_item_id().ok_or_else(|| {
            WorkOutlineError::unauthorized(format!(
                "This Chat is not associated with a work item; associate it before {what}. \
                 {UNASSOCIATED_WAY_OUT}"
            ))
            .into()
        })
    }

    /// The root a read-only outline tool reads from: the Chat's item, else,
    /// for a Chat with no item, the item it named (any item of its Space).
    fn read_root(&self, named: Option<&str>, what: &str) -> Result<String, AgentToolError> {
        match (self.current_item_id(), named) {
            (Some(item), _) => Ok(item),
            (None, Some(named)) => Ok(named.to_owned()),
            (None, None) => Err(WorkOutlineError::unauthorized(format!(
                "This Chat is not associated with a work item; pass workItemId for {what}, or \
                 associate the Chat. {UNASSOCIATED_WAY_OUT}"
            ))
            .into()),
        }
    }

    fn operation_id(&self, arguments: &Value) -> Result<String, AgentToolError> {
        let args: KeyArgs = parse_args(arguments)?;
        let key = agent_tools::validate_idempotency_key(args.idempotency_key.as_deref())
            .map_err(AgentToolError::invalid)?;
        Ok(agent_tools::operation_id(&self.grant.chat_id, key))
    }

    /// The operation id for the caller's `idempotencyKey`, or, when it is
    /// omitted, for the key `derive` builds (see `derived_idempotency_key`).
    /// Only naturally idempotent tools derive; the rest use `operation_id`.
    fn operation_id_or_derived(
        &self,
        arguments: &Value,
        derive: impl FnOnce() -> Result<String, AgentToolError>,
    ) -> Result<String, AgentToolError> {
        let args: KeyArgs = parse_args(arguments)?;
        if non_empty(args.idempotency_key).is_some() {
            return self.operation_id(arguments);
        }
        Ok(agent_tools::operation_id(&self.grant.chat_id, &derive()?))
    }

    /// The operation id for the caller's key or, when it is omitted, for a
    /// [`agent_tools::turn_idempotency_key`] that also takes `state` (see
    /// [`agent_tools::STATE_KEY_TOOLS`]): a repeat in one turn replays only
    /// while that state is unchanged.
    fn state_operation_id(&self, tool: &str, arguments: &Value, state: &[&str]) -> Result<String, AgentToolError> {
        self.operation_id_or_derived(arguments, || {
            Ok(agent_tools::turn_idempotency_key(tool, &self.grant.chat_id, &self.grant.run_id, arguments, state))
        })
    }

    /// A registry row's numeric field as text (`""` when absent): the state
    /// a derived key depends on, so a later call never replays an older one.
    fn row_stamp(&self, kind: &str, id: &str, field: &str) -> String {
        self.workspace
            .registry_row(kind, id)
            .and_then(|row| row.fields.get(field).and_then(Value::as_i64))
            .map(|stamp| stamp.to_string())
            .unwrap_or_default()
    }
}

/// An admin chat's resolution note carries "by admin chat <title> (granted
/// by Mikey)" so the origin chat can tell it from the user's own answer.
fn attributed_note(context: &CallContext, note: Option<String>) -> Option<String> {
    if context.admin_space.is_none() {
        return note;
    }
    let who = crate::admin::attribution(&context.chat_title);
    Some(match note {
        Some(note) => format!("{note} ({who})"),
        None => format!("Resolved {who}"),
    })
}

mod admin_tool;
mod project_coordination;
mod workflow_pack_tool;

fn non_empty(value: Option<String>) -> Option<String> {
    value.filter(|v| !v.trim().is_empty())
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct ClaimChildArgs {
    inputs_hash: String,
    #[serde(default)]
    reuse_chat_id: Option<String>,
    #[serde(default)]
    delivery_mode: Option<String>,
    /// The harness the child will run on, needed to check an account pin.
    #[serde(default)]
    harness: Option<mast_proto::HarnessId>,
    /// The managed account the caller named; authorized by the engine.
    #[serde(default)]
    account_id: Option<String>,
    requested_sandbox: Option<SandboxLevel>,
    requested_auto_approve: Option<bool>,
    /// The fingerprint this request had before it carried the requested
    /// posture. A key claimed under it replays instead of conflicting, so a
    /// launch whose reply was lost across an upgrade is not stranded.
    #[serde(default)]
    legacy_inputs_hash: Option<String>,
    /// The Space a new chat would be created in, and whether it gets a first
    /// turn: a Mast Manager's first turn in another Space is refused here,
    /// before the chat exists.
    #[serde(default)]
    space_id: Option<String>,
    #[serde(default)]
    first_turn: bool,
}

/// Ledger keys binding a `create_chat` operation to its inputs (the same
/// scheme as Work Outline mutations, under their own prefix).
fn child_chat_ledger_keys(operation_id: &str, inputs_hash: &str) -> (String, String) {
    (
        format!("agent-child-chat:op:{operation_id}"),
        format!("agent-child-chat:in:{inputs_hash}:{operation_id}"),
    )
}

fn build_job_view(job: &crate::build_jobs::Job) -> Value {
    json!({"jobId":job.id,"spaceId":job.space_id,"chatId":job.chat_id,
        "deviceId":job.device_id,"checkoutId":job.worktree_key,"cwd":job.cwd,
        "argv":job.argv,"state":job.state,"createdAt":job.created_at,"label":job.label,
        "headSha":job.head_sha,"startedAt":job.started_at,"finishedAt":job.finished_at,
        "exitCode":job.exit_code,"signal":job.signal,"summary":job.summary_json,
        "reason":job.reason,"slot":job.slot})
}

/// Which engine-reserved user request a caller is allowed to raise.
#[derive(Clone, Copy, PartialEq, Eq)]
enum ReservedCard {
    None,
    RuleProposal,
    Build,
}

/// Dedupe keys only the engine's own build approval cards may use.
const BUILD_APPROVAL_KEY_PREFIX: &str = "build:";

/// How long `bind_chat_worktree` waits for its git probes.
const BIND_WORKTREE_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(10);

/// Runs `work` on a thread of its own and waits at most `timeout` for it.
/// `None` when it did not finish in time (or could not start); the thread is
/// left to finish on its own, since a blocked git call cannot be cancelled.
pub(crate) fn run_with_deadline<T: Send + 'static>(
    name: &str,
    timeout: std::time::Duration,
    work: impl FnOnce() -> T + Send + 'static,
) -> Option<T> {
    let (tx, rx) = std::sync::mpsc::sync_channel(1);
    std::thread::Builder::new()
        .name(name.to_owned())
        .spawn(move || {
            let _ = tx.send(work());
        })
        .map_err(|error| tracing::warn!(%error, name, "cannot start a deadline thread"))
        .ok()?;
    match rx.recv_timeout(timeout) {
        Ok(value) => Some(value),
        Err(_) => {
            tracing::warn!(name, timeout_secs = timeout.as_secs(), "gave up waiting");
            None
        }
    }
}

pub(crate) fn is_build_approval_key(key: &str) -> bool {
    key.trim_start().starts_with(BUILD_APPROVAL_KEY_PREFIX)
}

/// The body of a build approval card: what the user is approving, in full. Everything but the
/// heading is in a code block, so none of it renders as Markdown.
fn build_approval_detail(job: &crate::build_jobs::Job) -> String {
    format!("Build job {}:\n```\nhost: {}\ncwd: {}\ncommit: {}\n{}\n```", job.id, job.host, job.cwd,
        job.head_sha.as_deref().unwrap_or("the working tree"), shell_words::join(&job.argv))
}

/// The commit checked out in `dir`.
fn checked_out_commit(dir: &std::path::Path) -> Option<String> {
    let out = mast_harness::git_command().arg("-C").arg(dir).args(["rev-parse", "--verify", "HEAD"]).output().ok()?;
    out.status.success().then(|| String::from_utf8_lossy(&out.stdout).trim().to_owned())
}

/// Apply the user's answers to `awaiting_approval` build jobs: approved queues, any other
/// resolution cancels. Called by the engine's queue loop and ahead of every `build_*` tool.
pub(crate) fn apply_build_approvals(jobs: &crate::build_jobs::BuildJobs, workspace: &WorkspaceHost) {
    let filter = crate::build_jobs::ListFilter { active_only: true, ..Default::default() };
    let Ok(active) = jobs.list(&filter) else { return };
    let mut snapshots = std::collections::HashMap::new();
    for job in active.into_iter().filter(|j| j.state == crate::build_jobs::JobState::AwaitingApproval) {
        let snapshot = snapshots.entry(job.space_id.clone()).or_insert_with(|| {
            mast_doc::materialize_work_outline(&job.space_id, &workspace.work_outline_inputs(&job.space_id))
        });
        let key = format!("build:{}", job.id);
        // The key names the job, so the card is found by it alone: an approved build's card
        // follows its owner to a successor while `job.chat_id` stays the first owner.
        let Some(request) = snapshot.user_action_requests.iter().find(|r| r.dedupe_key.as_deref() == Some(key.as_str()) && !r.is_open()) else { continue };
        let Some(resolution) = &request.resolution else { continue };
        let by_user = resolution.by.kind == mast_proto::WorkOutlineActorKind::User;
        // Only the user approves, and only a card that still shows exactly this job's command.
        let shown = request.info.as_deref() == Some(build_approval_detail(&job).as_str());
        let _ = if by_user && shown && resolution.outcome.as_deref() == Some("approved") {
            jobs.approve(&job.id).map(|_| ())
        } else {
            jobs.deny(&job.id, "approval was declined").map(|_| ())
        };
    }
}

/// The engine's agent RPC surface (one per `EngineRpc`).
pub struct AgentToolsService {
    tokens: Arc<AgentTokens>,
    workspace: WorkspaceHost,
    work_outline: Arc<WorkOutlineService>,
    doc_host: Option<DocHost>,
    /// Live Chat status for `work_outline_read_subtree` (engine assembly).
    sessions: Mutex<Option<SessionsEngine>>,
    /// Serializes `create_chat` input claims (check-then-mark).
    child_claims: Mutex<()>,
    /// Linear integration: `read_current` adds the linked ticket in Spaces
    /// with Linear on (the key itself never reaches the agent).
    linear: Mutex<Option<crate::linear::LinearService>>,
    /// Planning artifacts (`artifact_*` tools).
    artifacts: Mutex<Option<crate::artifacts::ArtifactsService>>,
    /// The spec loop driver (`spec_loop`); `None` until the engine wires one.
    spec_loop: Mutex<Option<Arc<crate::spec_loop_driver::SpecLoopDriver>>>,
    /// `(task id, current name)` of this device's scheduled tasks, for
    /// `briefing_read`; a plain reader, so it never retains the scheduler.
    scheduled_task_names: Mutex<Option<ScheduledTaskNames>>,
    /// Chat diff targets (`bind_chat_worktree`).
    diff_targets: Mutex<Option<crate::diff_targets::DiffTargets>>,
    diff_sync: Mutex<Option<crate::diff_sync::CheckoutDiffSync>>,
    /// PR state for the finished-worker rule.
    pr_ticket_cache: Mutex<Option<crate::pr_ticket_cache::PrTicketCache>>,
    /// Landings for the work queue's `queueCompletion: landed` rule.
    merge_queue: Mutex<Option<crate::merge_queue::MergeQueue>>,
    review_dispatch: Mutex<Option<crate::review_dispatch::ReviewDispatcher>>,
    external_runs: Mutex<Option<crate::external_runs::ExternalRuns>>,
    codespaces: Arc<Mutex<codespace::Launches>>,
    health_branches: crate::work_outline_health::DefaultBranchCache,
    /// Agent archives, for Recent changes / undo in the UI.
    archive_log: crate::archivable::AgentArchiveLog,
    #[allow(dead_code)] // constructed with the tools; no reader yet
    command_runs: command_run::CommandRuns,
    /// The engine's build queue, or why there is none.
    build_jobs: Mutex<Result<crate::build_jobs::BuildJobs, String>>,
    peer_data_dir: Option<std::path::PathBuf>,
}

impl AgentToolsService {
    /// Whether this chat is a Lead (or a peer-hosted Lead). Kept out of line:
    /// the async callers sit close to the debug worker stack budget.
    #[inline(never)]
    fn chat_is_lead(&self, chat_id: &str) -> bool {
        self.workspace.standing_role_of_chat(chat_id).is_some_and(|role| role.role == mast_proto::StandingRoleKind::Lead)
            || self.workspace.peer_lead_item(chat_id).is_some()
    }

    pub fn new(
        tokens: Arc<AgentTokens>,
        workspace: WorkspaceHost,
        work_outline: Arc<WorkOutlineService>,
        doc_host: Option<DocHost>,
    ) -> Self {
        Self {
            tokens,
            workspace,
            work_outline,
            doc_host,
            sessions: Mutex::new(None),
            child_claims: Mutex::new(()),
            linear: Mutex::new(None),
            artifacts: Mutex::new(None),
            spec_loop: Mutex::new(None),
            scheduled_task_names: Mutex::new(None),
            pr_ticket_cache: Mutex::new(None),
            merge_queue: Mutex::new(None),
            review_dispatch: Mutex::new(None),
            external_runs: Mutex::new(None),
            codespaces: Arc::default(),
            health_branches: crate::work_outline_health::DefaultBranchCache::default(),
            archive_log: crate::archivable::AgentArchiveLog::default(),
            diff_targets: Mutex::new(None),
            diff_sync: Mutex::new(None),
            command_runs: command_run::CommandRuns,
            build_jobs: Mutex::new(Err("no build queue is attached to this engine".into())),
            peer_data_dir: None,
        }
    }

    pub fn set_review_dispatch(&self, dispatch: crate::review_dispatch::ReviewDispatcher) {
        *lock(&self.review_dispatch) = Some(dispatch);
    }

    pub fn set_build_jobs(&self, jobs: crate::build_jobs::BuildJobs) {
        *lock(&self.build_jobs) = Ok(jobs);
    }

    pub(crate) fn set_build_queue_unavailable(&self, reason: String) {
        *lock(&self.build_jobs) = Err(reason);
    }

    pub(crate) fn with_peer_data_dir(mut self, dir: std::path::PathBuf) -> Self {
        self.peer_data_dir = Some(dir);
        self
    }

    /// Attach the external-runs poller's read side (`observed` in run lists).
    pub fn set_external_runs(&self, runs: crate::external_runs::ExternalRuns) {
        *lock(&self.external_runs) = Some(runs);
    }

    /// Attach the sessions engine (live Chat status in subtree reads).
    pub fn set_sessions(&self, sessions: SessionsEngine) {
        *lock(&self.sessions) = Some(sessions);
    }

    /// Attach the scheduled-task name reader (engine assembly).
    pub fn set_scheduled_task_names(&self, names: ScheduledTaskNames) {
        *lock(&self.scheduled_task_names) = Some(names);
    }

    /// Attach the engine's artifact service (engine assembly).
    pub fn set_spec_loop(&self, driver: Arc<crate::spec_loop_driver::SpecLoopDriver>) {
        *lock(&self.spec_loop) = Some(driver);
    }

    pub fn set_artifacts(&self, artifacts: crate::artifacts::ArtifactsService) {
        *lock(&self.artifacts) = Some(artifacts);
    }

    /// Attach the engine's diff targets service (engine assembly).
    pub fn set_diff_targets(&self, diff_targets: crate::diff_targets::DiffTargets) {
        *lock(&self.diff_targets) = Some(diff_targets);
    }

    pub fn set_diff_sync(&self, diff_sync: crate::diff_sync::CheckoutDiffSync) {
        *lock(&self.diff_sync) = Some(diff_sync);
    }

    /// The artifact service and the caller it acts for.
    /// `briefing_read`: read-only. Scheduled results are scoped to the
    /// caller's Space; `kind: manager-status` to the project the caller works in.
    fn briefing_read(&self, context: &CallContext, arguments: &Value) -> Result<Value, AgentToolError> {
        let (service, caller) = self.artifact_call(context)?;
        let task = arguments
            .get("task")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|task| !task.is_empty());
        let index_only = arguments.get("index").and_then(Value::as_bool).unwrap_or(false);
        let kind = match arguments.get("kind").and_then(Value::as_str).map(str::trim) {
            None | Some("") | Some("scheduled-results") => crate::briefing::BriefingKind::ScheduledResults,
            Some(mast_proto::MANAGER_STATUS_KIND) => crate::briefing::BriefingKind::ManagerStatus,
            Some("edition") => return self.briefing_edition(&caller.space_id, arguments),
            Some(other) => {
                return Err(AgentToolError::invalid(format!(
                    "kind must be scheduled-results, manager-status or edition, not {other:?}"
                )));
            }
        };
        let snapshot = self.work_outline.snapshot(&caller.space_id);
        let (entries, need_you) = match kind {
            crate::briefing::BriefingKind::ScheduledResults => {
                let names = lock(&self.scheduled_task_names).clone();
                let tasks = names.map(|names| names()).unwrap_or_default();
                let scope = crate::briefing::SpaceScope(&caller.space_id);
                let query = crate::briefing::BriefingQuery::new(kind)
                    .task(task)
                    .index_only(index_only)
                    .tasks(&tasks);
                let entries = crate::briefing::read(&service, &scope, &query, &caller.space_id)?;
                let requests = &snapshot.user_action_requests;
                let need_you = if task.is_some() {
                    crate::briefing::need_you_for(requests, &scope, &caller.space_id, &entries)
                } else {
                    crate::briefing::need_you_in_space(requests, &scope, &caller.space_id)
                };
                (entries, need_you)
            }
            crate::briefing::BriefingKind::ManagerStatus => {
                // The nearest project only: a manager reads its own project's
                // record, and a chat in a nested project never the enclosing one.
                // A chat outside any project has no record to read, which is an
                // empty answer, not an error, as before.
                let project = match crate::manager_status::managed_project(&self.workspace, &caller.chat_id) {
                    Some((_, project)) => Some(project),
                    None => caller
                        .work_item_id
                        .as_deref()
                        .and_then(|item| snapshot.project_root(item))
                        .map(|project| project.id.clone()),
                };
                let Some(project) = project else {
                    return Ok(json!({ "briefings": [], "needYou": 0 }));
                };
                let scope = crate::briefing::ProjectSubtreeScope::new(&caller.space_id, &project);
                let query = crate::briefing::BriefingQuery::new(kind).index_only(index_only);
                (crate::briefing::read(&service, &scope, &query, &caller.space_id)?, 0)
            }
        };
        Ok(json!({
            "briefings": entries.iter().map(crate::briefing::BriefingEntry::to_json).collect::<Vec<_>>(),
            "needYou": need_you,
        }))
    }

    /// `briefing_read {kind: "edition"}`: one Daily Briefing edition.
    /// `briefing` is `global`, `space:<id>` for the caller's own Space, or
    /// absent for the caller's Space; `date` is `YYYY-MM-DD`, today by
    /// default. The Global edition is assembled on this device; a Space
    /// edition is the stored one. An edition is at most 64 KB (D6), well
    /// under the single-briefing content limit.
    fn briefing_edition(&self, space_id: &str, arguments: &Value) -> Result<Value, AgentToolError> {
        let date = match arguments.get("date").and_then(Value::as_str).map(str::trim).filter(|d| !d.is_empty()) {
            None => None,
            Some(text) => Some(chrono::NaiveDate::parse_from_str(text, "%Y-%m-%d").map_err(|_| {
                AgentToolError::invalid(format!("date must be YYYY-MM-DD, not {text:?}"))
            })?),
        };
        let own = format!("space:{space_id}");
        let briefing = arguments
            .get("briefing")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|b| !b.is_empty())
            .unwrap_or(own.as_str());
        let now = chrono::Utc::now().timestamp_millis();
        let edition = if briefing == mast_proto::briefing::GLOBAL_BRIEFING_KEY {
            Some(crate::briefing_sync::global_edition_for_space(&self.workspace, space_id, date, now))
        } else if briefing == own {
            crate::briefing_sync::space_edition(&self.workspace, space_id, date, now)
                .map_err(AgentToolError::invalid)?
        } else {
            return Err(AgentToolError::invalid(format!(
                "briefing must be \"global\" or {own:?} (the caller's Space), not {briefing:?}"
            )));
        };
        let edition = edition.map(|mut edition| {
            crate::briefing_sync::fit_edition(&mut edition);
            edition
        });
        Ok(json!({ "briefing": briefing, "edition": edition }))
    }

    fn artifact_call(
        &self,
        context: &CallContext,
    ) -> Result<
        (
            crate::artifacts::ArtifactsService,
            crate::artifacts::AgentCaller,
        ),
        AgentToolError,
    > {
        let service = lock(&self.artifacts).clone().ok_or_else(|| {
            AgentToolError::refused(
                AgentToolErrorCode::Unsupported,
                "planning artifacts are not available on this engine",
            )
        })?;
        let caller = crate::artifacts::AgentCaller {
            chat_id: context.grant.chat_id.clone(),
            run_id: context.grant.run_id.clone(),
            space_id: context.grant.space_id.clone(),
            device_id: context.grant.device_id.clone(),
            work_item_id: context.current_item_id(),
        };
        Ok((service, caller))
    }

    /// Attach the engine's Linear service (engine assembly).
    pub fn set_linear(&self, linear: crate::linear::LinearService) {
        *lock(&self.linear) = Some(linear);
    }

    /// The Linear issue `identifier` for an agent: the cached copy, else a
    /// fetch bounded by [`LINEAR_READ_TIMEOUT`] (this runs on a blocking
    /// thread; the fetch runs on the engine's runtime). `Err(code)` on
    /// failure.
    fn linear_issue_for_agent(
        &self,
        identifier: &str,
        account_id: Option<&str>,
    ) -> Result<mast_proto::LinearIssueSummary, &'static str> {
        let Some(linear) = lock(&self.linear).clone() else {
            return Err("unavailable");
        };
        let linear = linear.for_account(account_id);
        if let Some(issue) = linear.cached_issue(identifier) {
            return Ok(issue);
        }
        let Ok(handle) = tokio::runtime::Handle::try_current() else {
            return Err("unavailable");
        };
        let (tx, rx) = std::sync::mpsc::channel();
        let identifier = identifier.to_owned();
        handle.spawn(async move {
            let _ = tx.send(linear.issue(&identifier, false).await);
        });
        match rx.recv_timeout(LINEAR_READ_TIMEOUT) {
            Ok(Ok(issue)) => Ok(issue),
            Ok(Err(error)) => Err(error.code.as_str()),
            Err(_) => Err("network"),
        }
    }

    /// `linearIssue` / `linearProject` fields of `read_current` for `item`
    /// (nearest issue / project reference on its path), only in a Space with
    /// Linear on.
    fn linear_context(
        &self,
        snapshot: &mast_proto::WorkOutlineSnapshot,
        item_id: &str,
    ) -> Option<Value> {
        if !snapshot.space_settings.linear_enabled {
            return None;
        }
        let mut out = serde_json::Map::new();
        if let Some(reference) =
            snapshot.nearest_linear_reference(item_id, mast_proto::linear::LINEAR_ISSUE_REFERENCE)
        {
            match self.linear_issue_for_agent(
                &reference.external_id,
                snapshot.space_settings.linear_account_id.as_deref(),
            ) {
                Ok(issue) => {
                    out.insert("linearIssue".into(), json!(issue));
                }
                Err(code) => {
                    out.insert(
                        "linearIssue".into(),
                        json!({
                            "identifier": reference.external_id,
                            "url": reference.url,
                            "unavailable": code,
                        }),
                    );
                }
            }
        }
        if let Some(reference) =
            snapshot.nearest_linear_reference(item_id, mast_proto::linear::LINEAR_PROJECT_REFERENCE)
        {
            out.insert(
                "linearProject".into(),
                json!(mast_proto::LinearProjectRef {
                    id: reference.external_id.clone(),
                    name: reference.cached_title.clone().unwrap_or_default(),
                    url: reference.url.clone(),
                }),
            );
        }
        (!out.is_empty()).then_some(Value::Object(out))
    }

    pub fn tokens(&self) -> &Arc<AgentTokens> {
        &self.tokens
    }

    /// `AgentAuthenticate`: who the token speaks for (token lookup and the
    /// Chat row only; no outline is materialized).
    pub fn authenticate(&self, token: &str) -> Result<AgentOrigin, AgentToolError> {
        let context = self.context(token, None)?;
        Ok(self.origin_for(&context))
    }

    pub(crate) fn authenticate_tool(&self, params: &AgentToolCallParams) -> Result<AgentOrigin, AgentToolError> {
        let context = self.context(&params.token, Some(params))?;
        let origin = self.origin_for(&context);
        Self::require_listed_tool(origin.catalog_role, &params.tool)?;
        Ok(origin)
    }

    fn origin_for(&self, context: &CallContext<'_>) -> AgentOrigin {
        let mut origin = context.grant.origin();
        origin.admin_space_id = context.admin_space.clone();
        origin.personal_assistant = context.personal_assistant;
        origin.mast_manager_enabled = self.tokens.personal_assistant().is_enabled();
        origin.manager_scope_item_id = context.manager_scope.clone();
        origin.space_manager_space_id = context.space_manager_space.clone();
        origin.catalog_role = self.catalog_role(context);
        origin
    }

    fn catalog_role(&self, context: &CallContext<'_>) -> Option<mast_proto::AgentRoleProfile> {
        use mast_proto::{AgentRoleProfile, StandingRoleKind};

        if context.space_manager_space.is_some() {
            return Some(AgentRoleProfile::SpaceManager);
        }
        if context.admin_space.is_some() || context.personal_assistant {
            return Some(AgentRoleProfile::Admin);
        }
        match self.workspace.standing_role_of_chat(&context.grant.chat_id).map(|role| role.role) {
            Some(StandingRoleKind::Manager) => Some(AgentRoleProfile::Manager),
            Some(StandingRoleKind::Lead) => Some(AgentRoleProfile::Lead),
            Some(StandingRoleKind::Coordinator) => Some(AgentRoleProfile::Coordinator),
            // A Lead a paired Manager started here holds no role row.
            _ if self.workspace.peer_lead_item(&context.grant.chat_id).is_some() => Some(AgentRoleProfile::Lead),
            _ if context.chat_has_parent => {
                let spec = self.workspace.chat_task_spec(&context.grant.chat_id, &context.grant.space_id);
                let stored = self.workspace.chat_launch_role(&context.grant.chat_id);
                narrowed_catalog_role(stored.as_deref(), spec.as_ref())
            }
            _ => None,
        }
    }

    /// What a leaf worker's packet is compiled with: the shared worker role
    /// prompt and tool list, the item's effective instructions (the packet
    /// drops the orchestration entries), the project's memory rules, the tier
    /// from its launch budget and the paths its task owns. Other roles get the
    /// default, which `agent_get_plan_for_role` ignores.
    fn worker_plan_scope(
        &self,
        context: &CallContext<'_>,
        role: Option<mast_proto::AgentRoleProfile>,
        service: &crate::artifacts::ArtifactsService,
        caller: &crate::artifacts::AgentCaller,
    ) -> crate::artifacts::WorkerPlanScope {
        let mut scope = crate::artifacts::WorkerPlanScope::default();
        if role != Some(mast_proto::AgentRoleProfile::Worker) {
            return scope;
        }
        if let Some(spec) = self.workspace.chat_task_spec(&context.grant.chat_id, &context.grant.space_id) {
            scope.tier = crate::context_slice::PacketTier::from_launch_tokens(spec.context_budget.launch_tokens);
            scope.owned_paths = spec.owned_paths;
        }
        scope.role_prompt = mast_proto::context_slice::WORKER_ROLE_PROMPT.to_owned();
        scope.tool_schemas = format!(
            "Your tools (their schemas are in your tool list): {}.",
            mast_proto::context_slice::WORKER_TOOL_NAMES.join(", ")
        );
        if let Some(item) = context.current_item_id() {
            scope.instructions = self
                .work_outline
                .snapshot(&context.grant.space_id)
                .effective_instructions(&item)
                .revision_entries();
        }
        scope.memory_rules = service.project_memory_rules(caller);
        scope
    }

    fn context(&self, token: &str, call: Option<&AgentToolCallParams>) -> Result<CallContext<'_>, AgentToolError> {
        let grant = self.tokens.authenticate(token)?;
        // The Chat must still exist in the Space the token was minted for
        // (Space is write-once; a deleted Chat ends the grant's use).
        let chat = self
            .workspace
            .chat(&grant.chat_id)
            .ok()
            .flatten()
            .ok_or_else(AgentToolError::unauthenticated)?;
        // A token with no Space belongs to a spaceless Mast Manager chat on
        // this device; it stays valid only while that chat is the Mast
        // Manager (checked below, with the designation).
        let spaceless = grant.space_id.is_empty()
            && chat.space_id.as_deref().is_none_or(str::is_empty)
            && chat.device_id == self.workspace.device_id();
        if !spaceless && chat.space_id.as_deref() != Some(grant.space_id.as_str()) {
            return Err(AgentToolError::unauthenticated());
        }
        // Counted before the check: a call that passes it before a hand-off
        // commits is on the count from then until it ends, so the stop of the
        // handed-off chat waits for it. A call that blocks for a long time
        // without writing is not counted, or it would hold the successor.
        let in_flight = call
            .filter(|call| !Self::waits_without_writing(call))
            .map(|_| self.tokens.begin_call(&grant.chat_id));
        // Every call, read or write, passes here: a chat a hand-off ended is
        // refused, whatever it was granted before the hand-off.
        self.refuse_superseded(&grant.chat_id, call)?;
        // Test seam: an admitted call that can be held while a hand-off commits.
        self.tokens.manager_status().test_hook("agent_call_admitted", &grant.chat_id);
        let admin_space = self
            .tokens
            .admin()
            .live(&grant.chat_id)
            .filter(|g| g.space_id == grant.space_id)
            .map(|g| g.space_id);
        // A later run of the assistant's scheduled task is the assistant too.
        let personal_assistant = self
            .tokens
            .personal_assistant()
            .is_assistant(&chat, || self.workspace.read_chats().unwrap_or_default());
        if spaceless && !personal_assistant {
            // Cleared, turned off or handed on: the next call is refused.
            return Err(AgentToolError::unauthenticated());
        }
        // A Space Manager administers its own Space, read from the live role
        // row on every call, so turning it off or handing it on ends the
        // rights at the next call. A user's admin grant outranks it.
        let space_manager_space = if admin_space.is_some() || personal_assistant {
            None
        } else {
            self.workspace
                .space_manager_space_of_chat(&grant.chat_id)
                .filter(|space| *space == grant.space_id)
        };
        let admin_space = admin_space.or_else(|| space_manager_space.clone());
        // One precedence rule: a grant the user made on purpose (a Space
        // admin grant, or the personal-assistant designation) wins everywhere,
        // so the manager's narrower reach never applies on top of it.
        let (manager_scope, role_scope) = if admin_space.is_some() || personal_assistant {
            (None, None)
        } else {
            (self.manager_scope_of(&chat), self.role_scope_of(&chat))
        };
        Ok(CallContext {
            grant,
            workspace: &self.workspace,
            admin_space,
            space_manager_space,
            personal_assistant,
            manager_scope,
            role_scope,
            chat_title: chat.title.clone().unwrap_or_default(),
            chat_has_parent: chat.parent_chat_id.is_some(),
            publish_receipt: std::cell::Cell::new(None),
            admin_committed: std::cell::Cell::new(false),
            in_flight,
        })
    }

    /// Tools that block for the length of someone else's turn or a timer and
    /// write nothing themselves (a `send_message` with `wait` has already
    /// written when it starts waiting).
    fn waits_without_writing(call: &AgentToolCallParams) -> bool {
        let tool: &str = &call.tool;
        matches!(tool, "wait_for_turn" | "await_background" | "build_wait")
            || (tool == "send_message" && call.arguments.get("wait").and_then(Value::as_bool) == Some(true))
    }

    /// Refuse a chat that a terminal hand-off ended. The only call let through
    /// is a replay of the `hand_off_orchestrator` operation that made its
    /// recorded successor, which returns the recorded result.
    fn refuse_superseded(&self, chat_id: &str, call: Option<&AgentToolCallParams>) -> Result<(), AgentToolError> {
        let Some(successor) = self.workspace.superseded_by(chat_id) else {
            return Ok(());
        };
        if call.is_some_and(|call| Self::replays_hand_off(chat_id, &successor, call)) {
            return Ok(());
        }
        let message = match self.workspace.chat(&successor) {
            Ok(Some(_)) => format!("this chat was handed off to chat {successor}; only the successor can act"),
            _ => "this chat was handed off and its successor is unavailable; it cannot act".to_owned(),
        };
        Err(AgentToolError::refused(AgentToolErrorCode::Forbidden, message))
    }

    /// Whether `call` repeats the caller's own hand-off whose successor is
    /// `recorded` (the same idempotency key, no `sourceChat`).
    fn replays_hand_off(chat_id: &str, recorded: &str, call: &AgentToolCallParams) -> bool {
        if call.tool != mast_proto::agent_tools::tools::HAND_OFF_ORCHESTRATOR {
            return false;
        }
        let delegated = call.arguments.get("sourceChat").and_then(Value::as_str).is_some_and(|source| !source.trim().is_empty());
        let key = call.arguments.get("idempotencyKey").and_then(Value::as_str);
        let Ok(key) = agent_tools::validate_idempotency_key(key) else {
            return false;
        };
        let operation = agent_tools::operation_id(chat_id, key);
        !delegated
            && mast_proto::work_outline::derive_id(&operation, mast_proto::work_outline::roles::CHAT) == recorded
    }

    /// The project a manager chat manages right now: its role's scope item,
    /// only while the chat still holds that role (a superseded predecessor
    /// and a chat with no role get none) and the item is a live item of the
    /// chat's own Space. Read from the synced role record on every call, so a
    /// hand-off moves the grant and a rotation ends it at once.
    pub(crate) fn manager_scope_of(&self, chat: &mast_proto::Chat) -> Option<String> {
        self.live_role_scope(chat, |kind| kind == mast_proto::StandingRoleKind::Manager)
    }

    /// The item whose subtree the chat's role reaches with the chat tools:
    /// a project Manager's project, or an item role's own item. Only the
    /// chat tools read it; an item role never gains a Manager's powers.
    pub(crate) fn role_scope_of(&self, chat: &mast_proto::Chat) -> Option<String> {
        self.live_role_scope(chat, |kind| {
            kind == mast_proto::StandingRoleKind::Manager || crate::coordination_tier::is_item_role(kind)
        })
    }

    fn live_role_scope(&self, chat: &mast_proto::Chat, kinds: impl Fn(mast_proto::StandingRoleKind) -> bool) -> Option<String> {
        let role = self.workspace.standing_role_of_chat(&chat.id)?;
        if !kinds(role.role) {
            return None;
        }
        let space = chat.space_id.as_deref()?;
        let snapshot = self.work_outline.snapshot(space);
        snapshot
            .item(&role.scope_item_id)
            .filter(|item| item.archived_at.is_none())
            .map(|item| item.id.clone())
    }

    /// [`Self::manager_scope_of`] for the chat with this id, read now.
    pub(crate) fn manager_scope_now(&self, chat_id: &str) -> Option<String> {
        let chat = self.workspace.chat(chat_id).ok().flatten()?;
        self.manager_scope_of(&chat)
    }

    /// `AgentToolCall`: authenticate, authorize, and run one tool.
    ///
    /// Arguments are normalised first (guessed names such as `text` for
    /// `request` map to the real parameter), and an argument error carries
    /// the tool's expected parameters and an example call.
    pub fn call(&self, params: &AgentToolCallParams) -> Result<Value, AgentToolError> {
        match params.tool.as_str() {
            agent_tools::tools::CALL_ADMIT => return self.admit_lease(params),
            agent_tools::tools::CALL_RELEASE => return self.release_lease(params),
            _ => {}
        }
        let context = self.call_context(params)?;
        let mut arguments = agent_tools::normalize_arguments(&params.tool, &params.arguments);
        // A mutation that omits its key gets one derived from the call, the
        // chat and the turn: a same-turn retry replays, a later turn is new.
        agent_tools::fill_turn_idempotency_key(
            &params.tool,
            &context.grant.chat_id,
            &context.grant.run_id,
            &mut arguments,
        );
        // A command run without a key gets a fresh one, returned in its
        // state: the same command twice in one turn runs twice.
        if params.tool == tools::RUN_COMMAND
            && !agent_tools::has_explicit_key(&arguments)
            && let Some(object) = arguments.as_object_mut()
        {
            object.remove("idempotencyKey");
            object.insert(
                "idempotencyKey".into(),
                Value::String(format!("run-{}", uuid::Uuid::new_v4().simple())),
            );
        }
        // Reminder tracking is disabled along with the watcher. In particular,
        // ordinary tool calls must not retain per-chat state indefinitely.
        let result = self.dispatch(&context, &params.tool, &arguments);
        result.map_err(|error| match error {
            AgentToolError::Refused {
                code: AgentToolErrorCode::Invalid,
                message,
            } => AgentToolError::invalid(agent_tools::with_usage(&params.tool, &message)),
            AgentToolError::WorkOutline(mut error)
                if error.code == mast_proto::WorkOutlineErrorCode::Invalid =>
            {
                error.message = agent_tools::with_usage(&params.tool, &error.message);
                AgentToolError::WorkOutline(error)
            }
            AgentToolError::Artifact(mut error)
                if error.code == mast_proto::ArtifactErrorCode::Invalid =>
            {
                error.message = agent_tools::with_usage(&params.tool, &error.message);
                AgentToolError::Artifact(error)
            }
            other => other,
        })
    }

    /// Admit a mutation the MCP server runs for an agent through the engine
    /// (`agent_rpc`): a handed-off chat is refused here, and the returned guard
    /// keeps the call on the chat's count until the caller drops it, after the
    /// engine call it names has run. Returns the guard, the chat, the method and
    /// its params.
    pub(crate) fn admit_rpc(
        &self,
        params: &AgentToolCallParams,
    ) -> Result<(InFlightCall, String, String, Value), AgentToolError> {
        let mut context = self.call_context(params)?;
        let method = params.arguments.get("method").and_then(Value::as_str)
            .filter(|method| AGENT_RPC_METHODS.contains(method))
            .ok_or_else(|| AgentToolError::invalid("this call cannot be run for an agent"))?
            .to_owned();
        let inner = params.arguments.get("params").cloned().unwrap_or(Value::Null);
        let guard = context.in_flight.take()
            .ok_or_else(|| AgentToolError::invalid("this call cannot be counted"))?;
        Ok((guard, context.grant.chat_id.clone(), method, inner))
    }

    /// Admit a `peer_call`: a handed-off chat is refused here, before anything
    /// is sent, and the returned guard keeps the call on the chat's count. The
    /// detached task that runs the call owns the guard from then on.
    pub(crate) fn admit_peer_call(
        &self,
        params: &AgentToolCallParams,
    ) -> Result<(InFlightCall, String, crate::peer_call::PeerCallArgs), AgentToolError> {
        let mut context = self.call_context(params)?;
        let text = |name: &str| {
            params.arguments.get(name).and_then(Value::as_str).filter(|v| !v.trim().is_empty()).map(str::to_owned)
        };
        let peer = text("peer").ok_or_else(|| AgentToolError::invalid("peer is required"))?;
        let method = text("method").ok_or_else(|| AgentToolError::invalid("method is required"))?;
        let snapshot = params.arguments.get("snapshot").and_then(Value::as_bool).unwrap_or(false);
        let inner = params.arguments.get("params").cloned().unwrap_or(Value::Null);
        let guard = context.in_flight.take()
            .ok_or_else(|| AgentToolError::invalid("this call cannot be counted"))?;
        Ok((guard, context.grant.chat_id.clone(), crate::peer_call::PeerCallArgs { peer, method, params: inner, snapshot }))
    }

    /// Admit a call that runs outside the engine and hold it on the chat's
    /// count until `call_release`: the paired-device MCP server asks before it
    /// starts a mutation, so a handed-off chat is refused.
    fn admit_lease(&self, params: &AgentToolCallParams) -> Result<Value, AgentToolError> {
        let mut context = self.call_context(params)?;
        let call = context.in_flight.take()
            .ok_or_else(|| AgentToolError::invalid("this call cannot be counted"))?;
        let lease = self.tokens.begin_lease(&context.grant.chat_id, call);
        Ok(json!({ "lease": lease }))
    }

    /// End a lease. Deliberately not refused for a handed-off chat: the call it
    /// guards was admitted before the hand-off and must be able to finish.
    fn release_lease(&self, params: &AgentToolCallParams) -> Result<Value, AgentToolError> {
        let grant = self.tokens.authenticate(&params.token)?;
        if let Some(lease) = params.arguments.get("lease").and_then(Value::as_str) {
            self.tokens.end_lease(&grant.chat_id, lease);
        }
        Ok(json!({}))
    }

    /// Build and authorize one call context before entering a tool's own checks.
    fn call_context(&self, params: &AgentToolCallParams) -> Result<CallContext<'_>, AgentToolError> {
        let context = self.context(&params.token, Some(params))?;
        Self::require_listed_tool(self.catalog_role(&context), &params.tool)?;
        Ok(context)
    }

    /// A Worker or Verifier may call its listed tools and mast-mcp's internal calls.
    fn require_listed_tool(role: Option<mast_proto::AgentRoleProfile>, tool: &str) -> Result<(), AgentToolError> {
        let listed: &[&str] = match role {
            Some(mast_proto::AgentRoleProfile::Worker) => &mast_proto::context_slice::WORKER_TOOL_NAMES,
            Some(mast_proto::AgentRoleProfile::Verifier) => &mast_proto::context_slice::VERIFIER_TOOL_NAMES,
            _ => return Ok(()),
        };
        if listed.contains(&tool) || mast_proto::context_slice::INTERNAL_TOOL_CALLS.contains(&tool) {
            return Ok(());
        }
        Err(AgentToolError::refused(AgentToolErrorCode::Forbidden, "tool is not available to this role"))
    }

    pub(crate) fn authorize_quota_status(
        &self,
        params: &AgentToolCallParams,
    ) -> Result<String, AgentToolError> {
        let context = self.call_context(params)?;
        let role = self.workspace.standing_role_of_chat(&context.grant.chat_id);
        let allowed = role.is_some_and(|role| {
            matches!(
                role.role,
                mast_proto::StandingRoleKind::Manager | mast_proto::StandingRoleKind::Lead | mast_proto::StandingRoleKind::Coordinator
            ) && self
                .work_outline
                .snapshot(&context.grant.space_id)
                .item(&role.scope_item_id)
                .is_some_and(|item| item.archived_at.is_none())
        });
        if !allowed {
            return Err(AgentToolError::refused(
                AgentToolErrorCode::Forbidden,
                "quota_status requires a current Manager or Lead role",
            ));
        }
        if !params
            .arguments
            .as_object()
            .is_some_and(|args| args.is_empty())
        {
            return Err(AgentToolError::invalid(
                "quota_status expects an empty object",
            ));
        }
        Ok(context.grant.chat_id)
    }

    fn dispatch(
        &self,
        context: &CallContext,
        tool: &str,
        arguments: &Value,
    ) -> Result<Value, AgentToolError> {
        match tool {
            tools::READ_CURRENT => Ok(self.read_current(context)),
            tools::GET_USER_ACTION_REQUEST => self.get_user_action_request(context, arguments),
            tools::READ_SUBTREE => self.read_subtree(context, arguments),
            tools::HEALTH => self.health(context, arguments),
            tools::WORK_QUEUE_READ => self.work_queue_read(context, arguments),
            tools::WORK_QUEUE_SET => self.work_queue_set(context, arguments),
            tools::WORK_QUEUE_PAUSE => self.work_queue_pause(context, arguments),
            tools::MERGE_QUEUE_ARM => self.merge_queue_arm(context, arguments),
            tools::LIVING_DOC_REGISTER => self.living_doc_register(context, arguments),
            tools::SPEC_LOOP => self.spec_loop(context, arguments),
            tools::CREATE_CHILD => self.create_child(context, arguments),
            tools::LINK => self.link(context, arguments),
            tools::EXTERNAL_RUN_UPSERT => self.external_run_upsert(context, arguments),
            tools::EXTERNAL_RUN_LIST => self.external_run_list(context, arguments),
            tools::CODESPACE_TASK => self.codespace_task(context, arguments),
            tools::ASSOCIATE_CURRENT_CHAT => self.associate_current_chat(context, arguments),
            tools::SET_STATUS => self.set_status(context, arguments),
            tools::CREATE_USER_ACTION_REQUEST => {
                self.create_user_action_request(context, arguments)
            }
            tools::RESOLVE_USER_ACTION_REQUEST => {
                self.resolve_user_action_request(context, arguments)
            }
            tools::ANSWER_USER_ACTION_REQUEST => {
                self.answer_user_action_request(context, arguments)
            }
            tools::APPLY_CONTAINER_TEMPLATE => self.apply_container_template(context, arguments),
            tools::PROPOSE_INSTRUCTION => self.propose_instruction(context, arguments),
            tools::DIRECTIVE_PROPOSE => self.directive_propose(context, arguments),
            tools::DIRECTIVE_LIST => self.directive_list(context, arguments),
            tools::DIRECTIVE_RECORD_COPY => self.directive_record_copy(context, arguments),
            tools::APPROVED_BUILD_VERDICT => self.approved_build_verdict(context, arguments),
            tools::APPROVED_BUILD_CONTROL => self.approved_build_control(context, arguments),
            tools::PROPOSE_APPROVAL_RULE => self.propose_approval_rule(context, arguments),
            tools::ADMIN => self.admin(context, arguments),
            tools::WORKFLOW_PACK_EXPORT
            | tools::WORKFLOW_PACK_PREVIEW_IMPORT
            | tools::WORKFLOW_PACK_APPLY
            | tools::WORKFLOW_PACK_UNDO
            | tools::WORKFLOW_PACK_RECEIPTS => self.workflow_pack_tool(context, tool, arguments),
            tools::QUEUE_CHILD_CHAT_TURN => self.queue_child_chat_turn(context, arguments),
            tools::CLAIM_CHILD_CHAT => self.claim_child_chat(context, arguments),
            tools::PROJECT_SCOPE_CHATS => Ok(self.project_scope_chats(context, arguments)),
            tools::CHAT_ARCHIVE_INFO => self.chat_archive_info(context, arguments),
            tools::CHAT_ARCHIVE => self.chat_archive(context, arguments),
            tools::REVIEW_GET => {
                let (service, caller) = self.artifact_call(context)?;
                let mut result = service.agent_review_get(&caller, arguments)?;
                if let Some(review) = result.get("review") {
                    let repo = review.pointer("/pr/repo").and_then(Value::as_str);
                    let number = review.pointer("/pr/number").and_then(Value::as_u64);
                    let reviewed_head = review
                        .pointer("/pr/headSha")
                        .and_then(Value::as_str)
                        .map(str::to_owned);
                    if let (Some(repo), Some(number), Some(reviewed_head)) =
                        (repo, number, reviewed_head)
                    {
                        let url = format!("https://github.com/{repo}/pull/{number}");
                        // The live PR cache wins only when it knows the head;
                        // otherwise keep the answer from the local PR ref.
                        let current = lock(&self.pr_ticket_cache).as_ref().and_then(|cache| {
                            cache
                                .status_for(None, None, Some(&url), None)
                                .pr
                                .and_then(|pr| pr.head_sha)
                        });
                        if let Some(current) = current {
                            result["stale"] =
                                (!current.eq_ignore_ascii_case(&reviewed_head)).into();
                            result["currentHeadSha"] = current.into();
                        }
                    }
                }
                Ok(result)
            }
            tools::REVIEW_PUBLISH => {
                let (service, caller) = self.artifact_call(context)?;
                Ok(service.agent_review_publish(&caller, arguments)?)
            }
            tools::ARTIFACT_PUBLISH => {
                let (service, caller) = self.artifact_call(context)?;
                let (reply, inserted) = service.agent_publish_with_receipt(&caller, arguments)?;
                context.publish_receipt.set(inserted);
                Ok(reply)
            }
            tools::ARTIFACT_GET_PLAN => {
                let (service, caller) = self.artifact_call(context)?;
                let role = self.catalog_role(context);
                let scope = self.worker_plan_scope(context, role, &service, &caller);
                let usage = lock(&self.sessions).as_ref().and_then(|sessions| sessions.token_usage());
                let ancestors = self.project_ancestors(&caller.space_id, caller.work_item_id.as_deref());
                let (plan_caller, inherited_from) = service.plan_reader(&caller, &ancestors);
                let mut reply = service.agent_get_plan_from(&caller, &plan_caller, role, &scope, |rows| {
                    if let Some(usage) = &usage {
                        usage.record_profile_diagnostics(&caller.chat_id, &caller.run_id, rows);
                    }
                })?;
                if let Some(item) = inherited_from {
                    reply["inheritedFromItemId"] = json!(item);
                }
                if let Some(docs) = self.readable_living_docs(&caller.space_id, role, caller.work_item_id.as_deref(), &ancestors) {
                    reply["livingDocs"] = docs;
                }
                Ok(reply)
            }
            tools::CONTEXT_READ_SLICE => {
                let (service, caller) = self.artifact_call(context)?;
                let usage = lock(&self.sessions).as_ref().and_then(|sessions| sessions.token_usage());
                let ancestors = self.project_ancestors(&caller.space_id, caller.work_item_id.as_deref());
                let (caller, _) = service.plan_reader(&caller, &ancestors);
                let reply = match usage {
                    Some(usage) => service.agent_context_read_slice(&caller, arguments, &usage),
                    None => service.agent_context_read_slice(&caller, arguments, &crate::context_slice::NoSink),
                };
                Ok(reply?)
            }
            tools::ARTIFACT_GET_DECISIONS => {
                let (service, caller) = self.artifact_call(context)?;
                Ok(service.agent_get_decisions(&caller, arguments)?)
            }
            tools::ARTIFACT_READ => {
                let (service, caller) = self.artifact_call(context)?;
                Ok(service.agent_read(&caller, arguments, context.personal_assistant)?)
            }
            tools::BRIEFING_READ => self.briefing_read(context, arguments),
            tools::ARTIFACT_RENDER_CHECK => {
                let (service, caller) = self.artifact_call(context)?;
                Ok(service.agent_render_check(&caller, arguments)?)
            }
            tools::BIND_CHAT_WORKTREE => self.bind_chat_worktree(context, arguments),
            tools::REPORT_FRICTION => self.report_friction(context, arguments),
            tools::LIST_FRICTION => self.list_friction(context, arguments),
            tools::DISMISS_FRICTION => self.dismiss_friction(context, arguments),
            tools::RUN_COMMAND => self.run_command(context, arguments),
            "build_enqueue" | "build_status" | "build_list" | "build_wait" | "build_log" | "build_cancel" => self.build_tool(context, tool, arguments),
            tools::COMMAND_STATUS => self.command_status(context, arguments),
            tools::PEER_COMMAND_STATUS => self.peer_command_status(context, arguments),
            tools::AWAIT_BACKGROUND => self.await_background(context, arguments),
            other => Err(AgentToolError::refused(
                AgentToolErrorCode::Unsupported,
                format!("unknown agent tool: {other}"),
            )),
        }
    }

    fn build_tool(&self, context: &CallContext, tool: &str, arguments: &Value) -> Result<Value, AgentToolError> {
        let jobs = lock(&self.build_jobs).clone().map_err(|why| AgentToolError::invalid(format!("build queue is unavailable: {why}")))?;
        let error = |e: crate::build_jobs::BuildJobError| AgentToolError::invalid(e.to_string());
        // The engine's queue loop applies approvals too; this makes an answer visible at once.
        apply_build_approvals(&jobs, &self.workspace);
        if tool == "build_enqueue" {
            return self.build_enqueue(context, &jobs, arguments);
        }
        // A Verifier starts no builds: it reads those of the chats on its own work item.
        let reviewed_item = (self.catalog_role(context) == Some(mast_proto::AgentRoleProfile::Verifier))
            .then(|| context.current_item_id()).flatten();
        let reviews = |job: &crate::build_jobs::Job| reviewed_item.is_some()
            && self.workspace.chat_assigned_work_item(&job.chat_id, &context.grant.space_id) == reviewed_item;
        if tool == "build_list" {
            let limit = arguments.get("limit").and_then(Value::as_u64).unwrap_or(50).clamp(1, 100) as usize;
            let filter = crate::build_jobs::ListFilter {
                chat_id: reviewed_item.is_none().then(|| context.grant.chat_id.clone()),
                space_id: Some(context.grant.space_id.clone()),
                active_only: arguments.get("activeOnly").and_then(Value::as_bool).unwrap_or(false),
                limit: reviewed_item.is_none().then_some(limit),
            };
            let visible: Vec<_> = jobs.list(&filter).map_err(error)?.iter()
                .filter(|job| reviewed_item.is_none() || job.chat_id == context.grant.chat_id || reviews(job))
                .take(limit).map(build_job_view).collect();
            return Ok(json!({"jobs": visible}));
        }
        let id = arguments.get("jobId").and_then(Value::as_str).filter(|s| !s.is_empty()).ok_or_else(|| AgentToolError::invalid("jobId is required"))?;
        let job = jobs.get(id).map_err(error)?;
        let readable = matches!(tool, "build_status" | "build_log") && reviews(&job);
        if job.space_id != context.grant.space_id || !(readable || jobs.is_waiter(id, &context.grant.chat_id).map_err(error)?) {
            return Err(AgentToolError::refused(AgentToolErrorCode::Forbidden, "build job is outside this chat"));
        }
        match tool {
            "build_status" => Ok(json!({"job":build_job_view(&job),"position":jobs.position(id).map_err(error)?})),
            "build_cancel" => {
                let job = self.cancel_build_job(&jobs, id, Some(&context.grant.chat_id))?;
                // A chat that shared another chat's job only leaves it; the job carries on.
                let detached = !jobs.is_waiter(id, &context.grant.chat_id).map_err(error)?;
                Ok(json!({"job":build_job_view(&job),"detached":detached}))
            }
            "build_wait" => { jobs.arm_wake(id, &context.grant.chat_id).map_err(error)?; Ok(json!({"job":build_job_view(&job),"wakeRegistered":true})) },
            "build_log" => {
                let offset = arguments.get("offset").and_then(Value::as_u64).unwrap_or(0);
                let max = arguments.get("maxBytes").and_then(Value::as_u64).unwrap_or(8192).clamp(1, 65536) as usize;
                let (text, next) = jobs.log_slice(&job, offset, max).map_err(error)?;
                Ok(json!({"text":text,"offset":offset,"nextOffset":next}))
            }
            _ => unreachable!(),
        }
    }

    /// Queue a validated argv. A Space `ApprovalRule` match queues it at once (and counts as a rule
    /// use); otherwise it waits in `awaiting_approval` behind an Approve Required Action.
    fn build_enqueue(&self, context: &CallContext, jobs: &crate::build_jobs::BuildJobs, arguments: &Value) -> Result<Value, AgentToolError> {
        let string_list = |key: &str| arguments.get(key).and_then(Value::as_array)
            .map(|items| items.iter().map(|v| v.as_str().map(str::to_owned)).collect::<Option<Vec<_>>>());
        let argv = string_list("argv").flatten().ok_or_else(|| AgentToolError::invalid("argv must be an array of strings"))?;
        crate::approval_commands::validate_build_argv(&argv).map_err(AgentToolError::invalid)?;
        let text = |key: &str| arguments.get(key).and_then(Value::as_str).map(str::trim).filter(|s| !s.is_empty()).map(str::to_owned);
        let chat = self.workspace.chat(&context.grant.chat_id).ok().flatten().ok_or_else(|| AgentToolError::invalid("the Chat no longer exists"))?;
        self.writable_config(context, &chat)?;
        let root = chat.cwd.as_deref().and_then(|c| std::fs::canonicalize(c).ok()).ok_or_else(|| AgentToolError::invalid("the Chat has no working directory"))?;
        let cwd = match text("cwd") {
            // A relative cwd is relative to the Chat's directory, never the engine's.
            Some(cwd) => std::fs::canonicalize(root.join(cwd)).map_err(|_| AgentToolError::invalid("cwd must be an existing directory"))?,
            None => root.clone(),
        };
        if !cwd.is_dir() || !cwd.starts_with(&root) {
            return Err(AgentToolError::invalid("cwd must be a directory inside the Chat's working directory"));
        }
        // A manifest that exists must not lead out of the build's directory through a link.
        if let Some(manifest) = crate::approval_commands::build_manifest_path(&argv)
            && let Ok(resolved) = std::fs::canonicalize(cwd.join(manifest))
            && !resolved.starts_with(&cwd)
        {
            return Err(AgentToolError::invalid("--manifest-path must stay inside cwd"));
        }
        if text("label").is_some_and(|label| crate::approval_commands::has_hidden_characters(&label)) {
            return Err(AgentToolError::invalid("label cannot contain control, bidirectional or invisible characters"));
        }
        let cwd_text = cwd.to_string_lossy().into_owned();
        // An omitted key derives from the call, the turn and the commit
        // checked out in cwd: a retry replays, a re-enqueue after a new
        // commit is a new job.
        let checked_out = checked_out_commit(&cwd).unwrap_or_default();
        let op_id = context.state_operation_id("build_enqueue", arguments, &[&cwd_text, &checked_out])?;
        let sessions = lock(&self.sessions).clone();
        let rule = sessions.as_ref().and_then(|s| s.match_build_rule(&context.grant.chat_id, &argv, &cwd_text));
        if rule.is_none() && context.current_item_id().is_none() {
            return Err(AgentToolError::invalid("no Space approval rule allows this command, and this chat has no work item to raise an approval on"));
        }
        let host_id = text("host").unwrap_or_else(|| jobs.config().default_host.clone());
        let remote = jobs.config().host(&host_id).is_some_and(|h| matches!(h.kind, crate::build_jobs::HostKind::Remote(_)));
        if remote && argv[0] != "cargo" {
            return Err(AgentToolError::invalid("only cargo commands run on a remote build host"));
        }
        // A remote host builds a commit, not this directory: default to the one checked out here.
        // A retry keeps the commit its first call resolved, even if the checkout has moved since.
        let first = jobs.operation_job(&op_id).map_err(|e| AgentToolError::invalid(e.to_string()))?;
        let head_sha = match text("headSha") {
            Some(sha) => Some(sha),
            None if first.is_some() => first.and_then(|job| job.head_sha),
            None if remote => Some(checked_out_commit(&cwd).ok_or_else(|| AgentToolError::invalid("headSha is required: cwd has no checked-out commit"))?),
            None => None,
        };
        if head_sha.as_deref().is_some_and(|sha| !(7..=64).contains(&sha.len()) || !sha.bytes().all(|b| b.is_ascii_hexdigit())) {
            return Err(AgentToolError::invalid("headSha must be a commit id of 7 to 64 hex digits"));
        }
        let new = crate::build_jobs::NewJob {
            op_id, chat_id: context.grant.chat_id.clone(), run_id: Some(context.grant.run_id.clone()),
            space_id: context.grant.space_id.clone(), device_id: context.grant.device_id.clone(),
            host: text("host"), worktree_key: cwd_text.clone(), cwd: cwd_text, branch: chat.branch.clone(),
            head_sha, argv: argv.clone(), label: text("label"),
            wake: arguments.get("wake").and_then(Value::as_bool).unwrap_or(true),
            integration: arguments.get("integration").and_then(Value::as_bool).unwrap_or(false),
            awaiting_approval: rule.is_none(), ..Default::default()
        };
        let queued = jobs.enqueue(new).map_err(|e| AgentToolError::invalid(e.to_string()))?;
        let mut job = queued.job;
        // This chat cancelled its part of a shared job: it can no longer read it, so say that
        // instead of handing back a job that every other build tool would refuse.
        if queued.replay && !jobs.is_waiter(&job.id, &context.grant.chat_id).map_err(|e| AgentToolError::invalid(e.to_string()))? {
            return Ok(json!({"jobId":job.id,"detached":true,"replay":true,
                "message":"this chat left this shared build with build_cancel; use a new idempotencyKey to build again"}));
        }
        let mut approval = None;
        if job.state == crate::build_jobs::JobState::AwaitingApproval {
            approval = match self.raise_build_approval(context, &job) {
                Ok(request) => request,
                // Nobody could ever answer for it: do not leave it holding a queue place.
                Err(error) => {
                    let _ = jobs.deny(&job.id, "the approval request could not be raised");
                    return Err(error);
                }
            };
            // Cancel can win before the card exists. Re-read after publishing so either
            // this call or the canceller can close it.
            job = jobs.get(&job.id).map_err(|error| AgentToolError::invalid(error.to_string()))?;
            self.close_cancelled_build_approval(&job)?;
            approval = live_build_approval(job.state, approval);
        } else if let (Some(rule), Some(sessions), false) = (&rule, &sessions, queued.replay || queued.coalesced) {
            sessions.record_build_rule_use(&context.grant.chat_id, rule, &shell_words::join(&argv));
        }
        Ok(json!({"job":build_job_view(&job),"position":queued.position,"coalesced":queued.coalesced,"replay":queued.replay,
            "approvalRequestId":approval,"matchedRule":rule}))
    }

    pub(crate) fn cancel_build_job(
        &self,
        jobs: &crate::build_jobs::BuildJobs,
        job_id: &str,
        requester: Option<&str>,
    ) -> Result<crate::build_jobs::Job, AgentToolError> {
        let job = jobs.cancel(job_id, requester)
            .map_err(|error| AgentToolError::invalid(error.to_string()))?;
        self.close_cancelled_build_approval(&job)?;
        Ok(job)
    }

    fn close_cancelled_build_approval(&self, job: &crate::build_jobs::Job) -> Result<(), AgentToolError> {
        if job.state != crate::build_jobs::JobState::Cancelled {
            return Ok(());
        }
        let key = format!("{BUILD_APPROVAL_KEY_PREFIX}{}", job.id);
        let snapshot = self.work_outline.snapshot(&job.space_id);
        if let Some(request) = snapshot.user_action_requests.iter().find(|request| {
            request.is_open()
                && request.dedupe_key.as_deref() == Some(key.as_str())
        }) {
            self.work_outline.mutate_as(
                &WorkOutlineMutation::ResolveUserActionRequest(ResolveUserActionRequestParams {
                    user_action_request_id: request.id.clone(),
                    operation_id: mast_proto::derive_id(&request.id, "build-cancel"),
                    outcome: Some("superseded".into()),
                    note: Some("The build was cancelled.".into()),
                    values: None,
                    via: None,
                    answer: None,
                }),
                &self.work_outline.system_actor(),
            )?;
        }
        Ok(())
    }

    fn raise_build_approval(&self, context: &CallContext, job: &crate::build_jobs::Job) -> Result<Option<String>, AgentToolError> {
        // The title and body come from the job alone: nothing the agent words itself.
        let mut command = shell_words::join(&job.argv);
        if let Some((cut, _)) = command.char_indices().nth(80) {
            command.truncate(cut);
            command.push('…');
        }
        let detail = build_approval_detail(job);
        if [job.cwd.as_str(), job.host.as_str()].iter().any(|text| crate::approval_commands::unsafe_on_a_card(text)) {
            return Err(AgentToolError::invalid("the directory or host name cannot be shown faithfully on an approval card"));
        }
        if detail.chars().count() > mast_proto::user_action_limits::MAX_REQUEST_INFO_CHARS {
            return Err(AgentToolError::invalid("the command is too long to show in full on an approval card; shorten it or add a Space approval rule"));
        }
        let reply = self.raise_user_action_request(context, &json!({
            "request": format!("Approve build: {command}"),
            "kind": "approve", "priority": "blocking",
            "dedupeKey": format!("{BUILD_APPROVAL_KEY_PREFIX}{}", job.id),
            "detail": detail,
        }), ReservedCard::Build)?;
        Ok(reply.get("userActionRequestId").and_then(Value::as_str).map(str::to_owned))
    }

    /// Apply one mutation as the token's Chat: `mutate_as` with the agent
    /// actor runs the shared policy under the registry lock, then the kill
    /// switch, the durable replay ledger, and one registry write.
    fn apply(
        &self,
        context: &CallContext,
        mutation: &WorkOutlineMutation,
    ) -> Result<WorkOutlineMutateReply, AgentToolError> {
        self.apply_scoped(context, mutation, context.admin_space.as_deref(), None)
    }

    /// [`Self::apply`] with `admin_space` in force. Only `work_outline_admin`
    /// passes a Space the chat has no admin grant for, after it has confined
    /// every step to the manager's project.
    fn apply_scoped(
        &self,
        context: &CallContext,
        mutation: &WorkOutlineMutation,
        admin_space: Option<&str>,
        guard: Option<&crate::work_outline::ManagerGuard>,
    ) -> Result<WorkOutlineMutateReply, AgentToolError> {
        let actor = self.work_outline.agent_actor(&context.grant.chat_id, None);
        Ok(self.work_outline.mutate_guarded(mutation, &actor, admin_space, guard)?)
    }

    fn resolve_work_item_id(&self, context: &CallContext, id: &str) -> Result<String, AgentToolError> {
        let snapshot = self.work_outline.snapshot(&context.grant.space_id);
        match resolve_id(id, snapshot.items.iter().map(|item| item.id.as_str()), "work item") {
            Err(AgentToolError::Refused { ref message, .. }) if message.contains("not found") => Ok(id.trim().to_owned()),
            result => result,
        }
    }

    fn resolve_request_id(&self, context: &CallContext, id: &str) -> Result<String, AgentToolError> {
        let snapshot = self.work_outline.snapshot(&context.grant.space_id);
        let root = context.current_item_id();
        let requests: Vec<_> = snapshot.user_action_requests.iter().filter(|request| {
            context.admin_space.as_deref() == Some(request.space_id.as_str())
                || request.chat_id == context.grant.chat_id
                || self.workspace.chat(&request.chat_id).ok().flatten().is_some_and(|chat| chat.parent_chat_id.as_deref() == Some(context.grant.chat_id.as_str()))
                || root.as_deref().is_some_and(|root| in_agent_scope(&snapshot, root, &request.work_item_id))
        }).collect();
        match resolve_id(id, snapshot.user_action_requests.iter().map(|request| request.id.as_str()), "request") {
            Ok(id) => Ok(id),
            Err(AgentToolError::Refused { ref message, .. }) if message.contains("not found") => {
                let open = requests.iter().filter(|request| request.is_open()).map(|request| request.id.as_str()).collect::<Vec<_>>().join(", ");
                Err(WorkOutlineError::new(mast_proto::work_outline::WorkOutlineErrorCode::NotFound, format!("request not found; open requests in your scope: {}", if open.is_empty() { "(none)" } else { &open })).into())
            }
            Err(error) => Err(error),
        }
    }

    // ---- tools ---------------------------------------------------------------

    fn report_friction(
        &self,
        context: &CallContext,
        arguments: &Value,
    ) -> Result<Value, AgentToolError> {
        let args: ReportFrictionArgs = parse_args(arguments)?;
        let chat = self
            .workspace
            .chat(&context.grant.chat_id)
            .map_err(|e| AgentToolError::invalid(e.to_string()))?
            .ok_or_else(|| AgentToolError::invalid("calling chat not found"))?;
        let harness_id = lock(&self.sessions)
            .as_ref()
            .and_then(|sessions| {
                sessions.run_harness(&context.grant.chat_id, &context.grant.run_id)
            })
            .or_else(|| chat.config.as_ref().map(|config| config.harness));
        let harness = harness_id
            .and_then(|id| serde_json::to_value(id).ok())
            .and_then(|value| value.as_str().map(str::to_owned))
            .unwrap_or_else(|| "unknown".into());
        let now = chrono::Utc::now().timestamp_millis();
        let report = mast_proto::FrictionReport {
            id: String::new(),
            space_name: None,
            kind: args.kind,
            summary: mast_harness::redact::redact_secrets(&args.summary),
            what_happened: mast_harness::redact::redact_secrets(&args.what_happened),
            workaround: args.workaround.map(|value| mast_harness::redact::redact_secrets(&value)),
            suggestion: args.suggestion.map(|value| mast_harness::redact::redact_secrets(&value)),
            approval: args.approval.map(|mut approval| {
                approval.command = mast_harness::redact::redact_secrets(&approval.command);
                approval.why = mast_harness::redact::redact_secrets(&approval.why);
                // Only the engine's own capture can vouch for an exact command.
                approval.exact = false;
                approval
            }),
            severity: args.severity,
            links: args.links,
            provenance: mast_proto::FrictionProvenance {
                chat_id: context.grant.chat_id.clone(),
                harness,
                model: chat
                    .actual_model
                    .or_else(|| chat.config.and_then(|c| c.model)),
                space_id: context.grant.space_id.clone(),
                work_item_id: context.current_item_id(),
                branch: chat.branch,
                created_at: now,
                source: mast_proto::FrictionSource::Agent, file_name: None,
            },
            fingerprint: String::new(),
            occurrences: 0,
            occurrence_history: Vec::new(),
            last_seen: now,
            status: mast_proto::FrictionStatus::Open,
            promoted_item_id: None,
            promoted_at: None,
        };
        let report = self
            .workspace
            .record_friction(report)
            .map_err(|e| AgentToolError::invalid(e.to_string()))?;
        Ok(json!({ "report": report }))
    }

    fn list_friction(
        &self,
        context: &CallContext,
        arguments: &Value,
    ) -> Result<Value, AgentToolError> {
        let args: ListFrictionArgs = parse_args(arguments)?;
        let all_spaces = match args.scope.as_deref().unwrap_or("space") {
            "space" => false,
            "allSpaces" => true,
            _ => return Err(AgentToolError::invalid("scope must be space or allSpaces")),
        };
        if all_spaces && !lock(&self.sessions).as_ref().is_some_and(|sessions| sessions.all_spaces_friction_granted(&context.grant.space_id)) {
            return Err(WorkOutlineError::unauthorized("Turn on Read Mast friction from all Spaces in the Space settings").into());
        }
        let mut reports = if all_spaces {
            self.workspace.mast_friction_reports(&context.grant.space_id, args.kind, args.status, args.since, args.limit.unwrap_or(100), None, None)
        } else {
            self.workspace.friction_reports(&context.grant.space_id)
        };
        reports.retain(|report| {
            args.kind.is_none_or(|kind| report.kind == kind)
                && args.status.is_none_or(|status| report.status == status)
                && args.since.is_none_or(|since| report.last_seen >= since)
        });
        reports.sort_by(|a, b| b.last_seen.cmp(&a.last_seen).then_with(|| a.id.cmp(&b.id)));
        let total = reports.len();
        reports.truncate(args.limit.unwrap_or(FRICTION_DEFAULT_LIMIT).min(500));
        let returned = reports.len();
        let full = args.full;
        let spaces = if all_spaces { self.workspace.read_spaces().map_err(|error| AgentToolError::invalid(error.to_string()))? } else { Vec::new() };
        let reports: Vec<Value> = reports.into_iter().map(|report| {
            let space_id = report.provenance.space_id.clone();
            let space_name = spaces.iter().find(|space| space.id == space_id).map(|space| space.display_name()).unwrap_or("Unknown Space");
            if all_spaces && space_id != context.grant.space_id {
                return crate::workspace_host::foreign_friction_view(&report, space_name);
            }
            let reason = self.workspace.registry_row(mast_doc::registry::friction::KIND_FRICTION_REPORTS, &report.id).and_then(|row| row.fields.get("dismissalReason").cloned());
            let mut value = json!(report);
            if all_spaces {
                value["spaceId"] = json!(space_id);
                value["spaceName"] = json!(space_name);
            }
            if let Some(reason) = reason { value["dismissalReason"] = reason; }
            if !full
                && let Some(object) = value.as_object_mut() {
                object.remove("occurrenceHistory");
                for key in ["whatHappened", "workaround", "suggestion"] {
                    let cut = object.get(key).and_then(Value::as_str).filter(|t| t.chars().count() > FRICTION_TEXT_CAP).map(|t| t.chars().take(FRICTION_TEXT_CAP).collect::<String>());
                    if let Some(cut) = cut {
                        object.insert(key.into(), json!(cut));
                        object.insert(format!("{key}Truncated"), json!(true));
                    }
                }
            }
            value
        }).collect();
        let mut reply = json!({ "reports": reports });
        if returned < total {
            reply["total"] = json!(total);
            reply["omitted"] = json!(total - returned);
        }
        Ok(reply)
    }

    fn dismiss_friction(&self, context: &CallContext, arguments: &Value) -> Result<Value, AgentToolError> {
        let id = arguments.get("id").and_then(Value::as_str).unwrap_or("").trim();
        let reason = arguments.get("reason").and_then(Value::as_str).unwrap_or("").trim();
        if id.is_empty() || reason.is_empty() || reason.chars().count() > 1000 {
            return Err(AgentToolError::invalid("id and reason (at most 1000 characters) are required"));
        }
        let direct_children = self.workspace.read_chats().map_err(|error| AgentToolError::invalid(error.to_string()))?.iter().any(|chat| chat.space_id.as_deref() == Some(&context.grant.space_id) && chat.parent_chat_id.as_deref() == Some(&context.grant.chat_id));
        let snapshot = self.work_outline.snapshot(&context.grant.space_id);
        let project_workers = context.current_item_id().and_then(|item| snapshot.worker_destination_for(&item)).is_some_and(|destination| {
            snapshot.assignments.iter().any(|assignment| assignment.chat_id != context.grant.chat_id && assignment.work_item_id.as_deref().is_some_and(|item| snapshot.is_within(destination, item)))
        });
        let orchestrator = direct_children || project_workers;
        if context.admin_space.as_deref() != Some(&context.grant.space_id) && !orchestrator {
            return Err(WorkOutlineError::unauthorized("Only orchestrator or admin chats may dismiss friction").into());
        }
        if self.workspace.registry_row(mast_doc::registry::friction::KIND_FRICTION_REPORTS, id)
            .and_then(|row| row.fields.get("provenance").and_then(|value| value.get("spaceId")).and_then(Value::as_str).map(str::to_owned))
            .is_some_and(|space_id| space_id != context.grant.space_id) {
            return Err(WorkOutlineError::unauthorized("Reports from another Space cannot be dismissed").into());
        }
        let reports = self.workspace.friction_reports(&context.grant.space_id);
        let id = resolve_id(id, reports.iter().map(|report| report.id.as_str()), "friction report")?;
        let report = reports.iter().find(|report| report.id == id).expect("resolved report");
        let report = self.workspace.dismiss_friction(&context.grant.space_id, &report.fingerprint, reason).map_err(|error| AgentToolError::invalid(error.to_string()))?;
        Ok(json!({"report": report, "dismissalReason": reason}))
    }

    /// `bind_chat_worktree`: record a worktree as the calling Chat's diff
    /// target. Its git probes run on their own thread with a deadline
    /// ([`BIND_WORKTREE_TIMEOUT`]): a git that hangs (a stuck lock, a slow
    /// filesystem) used to hold the call for 300 s and more.
    fn bind_chat_worktree(
        &self,
        context: &CallContext,
        arguments: &Value,
    ) -> Result<Value, AgentToolError> {
        let args: BindWorktreeArgs = parse_args(arguments)?;
        // Binding is a find-or-add plus select, so without a key it needs no
        // replay ledger: a repeat re-selects the same target (a derived key
        // would instead replay a stale selection after binding another path).
        let key: KeyArgs = parse_args(arguments)?;
        let operation_id = match non_empty(key.idempotency_key) {
            Some(_) => Some(context.operation_id(arguments)?),
            None => None,
        };
        let path = args.path.as_deref().map(str::trim).unwrap_or_default();
        if path.is_empty() {
            return Err(AgentToolError::invalid(
                "path is required: the absolute top-level folder of the worktree",
            ));
        }
        let diff_targets = lock(&self.diff_targets).clone().ok_or_else(|| {
            AgentToolError::refused(
                AgentToolErrorCode::Unsupported,
                "diff targets are not available",
            )
        })?;
        let chat_id = &context.grant.chat_id;
        let bind = {
            let (chat_id, path, operation_id) = (chat_id.clone(), path.to_owned(), operation_id.clone());
            move || diff_targets.bind(&chat_id, &path, ChatDiffTargetSource::Agent, operation_id.as_deref())
        };
        let Some(result) = run_with_deadline("bind-chat-worktree", BIND_WORKTREE_TIMEOUT, bind) else {
            return Err(AgentToolError::refused(
                AgentToolErrorCode::Internal,
                format!(
                    "bind_chat_worktree gave up after {} s: git did not answer for {path} (a stuck \
                     index.lock or a slow disk?). The bind may still finish in the background; check \
                     `git -C {path} status` and call bind_chat_worktree again with the same arguments.",
                    BIND_WORKTREE_TIMEOUT.as_secs()
                ),
            ));
        };
        let outcome = result.map_err(|e| match e {
            DiffTargetError::NotLocal { .. } => {
                AgentToolError::refused(AgentToolErrorCode::Forbidden, e.to_string())
            }
            other => AgentToolError::invalid(other.to_string()),
        })?;
        Ok(json!({
            "chatId": chat_id,
            "path": outcome.path,
            "branch": outcome.branch,
            "headSha": outcome.head_sha,
            "repoName": outcome.repo_name,
            "selected": outcome.selected,
            "replayed": outcome.replayed,
            "targets": outcome.reply.targets,
        }))
    }

    fn read_current(&self, context: &CallContext) -> Value {
        let mut unassociated = json!({
            "chatId": context.grant.chat_id,
            "spaceId": context.grant.space_id,
            "workItem": null,
            "effectiveInstructions": null,
            "openUserActionRequests": [],
            "note": format!("This Chat is not associated with a work item. Use \
                     work_outline_associate_current_chat to associate it with one of this \
                     Space's items (entryPoints lists its projects and top-level items) \
                     before using the Work Outline tools that write. {UNASSOCIATED_WAY_OUT}"),
        });
        // The shared read model: the item, its effective instructions, and
        // the open requests this Chat raised, from ONE snapshot (the path
        // and children below read the same one).
        let snapshot = self.work_outline.snapshot(&context.grant.space_id);
        let Ok(agent) = self.work_outline.agent_context_in(
            &context.grant.chat_id,
            &context.grant.space_id,
            &snapshot,
        ) else {
            unassociated["entryPoints"] = json!(snapshot.entry_points());
            return unassociated;
        };
        let item = &agent.work_item;
        let mut path = Vec::new();
        let mut cursor = Some(item.id.clone());
        while let Some(id) = cursor {
            let Some(node) = snapshot.item(&id) else {
                break;
            };
            path.push(json!({ "id": node.id, "title": node.title }));
            if path.len() > snapshot.items.len() {
                break;
            }
            cursor = node.parent_work_item_id.clone();
        }
        path.reverse();
        let children: Vec<Value> = item
            .child_ids
            .iter()
            .filter_map(|id| snapshot.item(id))
            .filter(|child| child.archived_at.is_none())
            .map(|child| {
                json!({
                    "id": child.id,
                    "title": child.title,
                    "status": child.status,
                    "effectiveStatus": child.effective_status,
                    "waitingUntil": child.waiting_until,
                    "waitingReason": child.waiting_reason,
                })
            })
            .collect();
        let linear = self.linear_context(&snapshot, &item.id);
        let mut reply = json!({
            "chatId": agent.chat_id,
            "spaceId": agent.space_id,
            "assignmentGeneration": snapshot.assignments.iter()
                .find(|assignment| assignment.chat_id == agent.chat_id)
                .and_then(|assignment| assignment.generation.as_deref()),
            "workItem": {
                "id": item.id,
                "title": item.title,
                "description": item.description,
                "status": item.status,
                "effectiveStatus": item.effective_status,
                "waitingUntil": item.waiting_until,
                "waitingReason": item.waiting_reason,
                "parentWorkItemId": item.parent_work_item_id,
                "archived": item.archived_at.is_some(),
                "path": path,
                "children": children,
            },
            "callerIsLead": self.chat_is_lead(&context.grant.chat_id),
            "effectiveInstructions": agent.effective_instructions,
            "openUserActionRequests": agent.open_user_action_requests,
            "userActionRequests": snapshot.user_action_requests.iter().filter(|r| r.chat_id == context.grant.chat_id).collect::<Vec<_>>(),
            "note": "You may create children under this item or its descendants, set their \
                     status to active or completed, ask the user for an action on this item, \
                     resolve requests you or chats you created raised, and propose \
                     instructions for it, its parent, or the Space root.",
        });
        if let (Some(Value::Object(linear)), Some(object)) = (linear, reply.as_object_mut()) {
            object.extend(linear);
        }
        // Project templates: where workers this Chat creates go (set only
        // when its project has a live destination the Chat is not inside).
        if let Some(destination) = snapshot.worker_destination_for(&item.id)
            && let Some(object) = reply.as_object_mut()
        {
            object.insert("workerDestinationId".into(), json!(destination));
        }
        reply
    }

    fn create_child(
        &self,
        context: &CallContext,
        arguments: &Value,
    ) -> Result<Value, AgentToolError> {
        let args: CreateChildArgs = parse_args(arguments)?;
        let operation_id = context.operation_id(arguments)?;
        if let Some(worker) = &args.read_only_worker {
            let mut harness = worker.harness;
            if worker.use_manager_default
                && self.workspace.standing_role_of_chat(&context.grant.chat_id)
                    .is_some_and(|role| role.role == mast_proto::StandingRoleKind::Manager)
            {
                // The same Worker default the launch resolves for this item.
                let item = match non_empty(args.parent_work_item_id.clone()) {
                    Some(id) => self.resolve_work_item_id(context, &id).ok(),
                    None => context.current_item_id(),
                };
                let resolved = item.and_then(|item| {
                    mast_proto::resolve(
                        &self.work_outline.snapshot(&context.grant.space_id),
                        &item,
                        mast_proto::LaunchRole::Worker,
                        &mast_proto::ExplicitChoice::default(),
                    )
                    .model
                    .value
                });
                let default = resolved.unwrap_or_else(mast_proto::default_manager_worker_model);
                if let Ok(default) = serde_json::from_value(Value::String(default.harness)) {
                    harness = default;
                }
            }
            if !mast_harness::capabilities(harness).read_only {
                return Err(WorkOutlineError::new(
                    mast_proto::work_outline::WorkOutlineErrorCode::Capability,
                    format!("{harness:?} cannot enforce the read-only sandbox; choose Claude Code or Codex"),
                ).into());
            }
        }
        let reference = args
            .linear_issue
            .as_deref()
            .map(parse_linear_issue)
            .transpose()?;
        let status = match args.status.as_deref().map(str::trim) {
            None | Some("") | Some("pending") => None,
            Some("active") => Some(WorkItemStatus::Active),
            Some(other) => {
                return Err(AgentToolError::invalid(format!(
                    "status must be pending or active for a new item, not {other:?}"
                )));
            }
        };
        // Include the optional reference in the replay contract. The item and
        // its reference are separate idempotent mutations, so a retry can
        // finish an interrupted link without accepting different inputs.
        {
            let input_hash = derive_id(
                &serde_json::to_string(&args).expect("create child arguments serialize"),
                "create-child-inputs",
            );
            let operation_key = format!("agent-child-item:op:{operation_id}");
            let input_key = format!("agent-child-item:in:{operation_id}:{input_hash}");
            let _serial = lock(&self.child_claims);
            if self.workspace.ledger_holds(&operation_key) {
                if !self.workspace.ledger_holds(&input_key) {
                    return Err(WorkOutlineError::new(
                        mast_proto::work_outline::WorkOutlineErrorCode::OperationConflict,
                        "idempotencyKey was already used with different inputs",
                    ).into());
                }
            } else {
                self.workspace.ledger_mark(&input_key).map_err(|e| AgentToolError::invalid(e.to_string()))?;
                self.workspace.ledger_mark(&operation_key).map_err(|e| AgentToolError::invalid(e.to_string()))?;
            }
        }
        // No explicit parent: workers of a project go to its worker
        // destination, anything else under the Chat's own item.
        let mut to_destination = false;
        let parent = match non_empty(args.parent_work_item_id) {
            Some(id) => Some(self.resolve_work_item_id(context, &id)?),
            None => context.current_item_id().map(|current| {
                let snapshot = self.work_outline.snapshot(&context.grant.space_id);
                match snapshot.worker_destination_for(&current) {
                    Some(destination) => {
                        to_destination = true;
                        destination.to_owned()
                    }
                    None => current,
                }
            }),
        };
        let mutation = WorkOutlineMutation::CreateWorkItem(CreateWorkItemParams {
            space_id: context.grant.space_id.clone(),
            parent_work_item_id: parent.clone(),
            placement: args.placement.unwrap_or_default(),
            title: args.title,
            description: non_empty(args.description),
            status,
            operation_id: operation_id.clone(),
        });
        let reply = self.apply(context, &mutation)?;
        if let (Some(reference), Some(item_id)) = (reference, reply.work_item_id.as_deref()) {
            self.apply_reference(
                context,
                item_id,
                reference,
                derive_id(&operation_id, "create-child-reference"),
            )?;
        }
        Ok(json!({
            "workItemId": reply.work_item_id,
            "parentWorkItemId": parent,
            "resolvedToWorkerDestination": to_destination,
            "createdByChatId": context.grant.chat_id,
        }))
    }

    fn apply_reference(
        &self,
        context: &CallContext,
        item_id: &str,
        reference: ExternalReference,
        operation_id: String,
    ) -> Result<Value, AgentToolError> {
        let reply = self.apply(
            context,
            &WorkOutlineMutation::CreateWorkItemExternalReference(
                CreateWorkItemExternalReferenceParams {
                    work_item_id: item_id.to_owned(),
                    provider: reference.provider.into(),
                    reference_type: reference.reference_type.into(),
                    external_id: reference.external_id,
                    url: reference.url,
                    cached_title: None,
                    operation_id,
                },
            ),
        )?;
        Ok(json!({"workItemId": item_id, "referenceId": reply.reference_id}))
    }

    fn link(&self, context: &CallContext, arguments: &Value) -> Result<Value, AgentToolError> {
        let args: LinkArgs = parse_args(arguments)?;
        let operation_id = context.operation_id(arguments)?;
        let item_id = self.resolve_work_item_id(context, &args.work_item_id)?;
        let root = context.require_item("linking a work item")?;
        let snapshot = self.work_outline.snapshot(&context.grant.space_id);
        if !snapshot.is_within(&root, &item_id) && item_id != root {
            return Err(WorkOutlineError::unauthorized(
                "Agents may only link their own work item and its descendants",
            )
            .into());
        }
        let reference = match (args.linear_issue.as_deref(), args.linear_project.as_deref(), args.pull_request.as_deref()) {
            (Some(issue), None, None) => parse_linear_issue(issue)?,
            (None, Some(project), None) => parse_linear_project(project)?,
            (None, None, Some(pr)) => parse_pull_request(pr)?,
            _ => {
                return Err(AgentToolError::invalid(
                    "provide exactly one of linearIssue, linearProject, or pullRequest",
                ));
            }
        };
        self.apply_reference(context, &item_id, reference, operation_id)
    }

    /// Register or update a run outside a local harness on the caller's item or
    /// a descendant. Identity is `(item, runTag)`, so the call is naturally
    /// idempotent: without an `idempotencyKey` one is derived from the call and
    /// the run's last update, so a retry replays and a later change does not.
    fn external_run_upsert(
        &self,
        context: &CallContext,
        arguments: &Value,
    ) -> Result<Value, AgentToolError> {
        let args: ExternalRunUpsertArgs = parse_args(arguments)?;
        let root = context.require_item("recording an external run")?;
        let item_id = match non_empty(args.work_item_id.clone()) {
            Some(id) => self.resolve_work_item_id(context, &id)?,
            None => root.clone(),
        };
        let snapshot = self.work_outline.snapshot(&context.grant.space_id);
        if !snapshot.is_within(&root, &item_id) {
            return Err(WorkOutlineError::unauthorized(
                "Agents may only record runs on their own work item and its descendants",
            )
            .into());
        }
        let outcome = match args.outcome.as_deref() {
            None => None,
            Some(word) => Some(mast_proto::ExternalRunOutcome::parse(word).ok_or_else(|| {
                AgentToolError::invalid("outcome must be done, failed or abandoned")
            })?),
        };
        let run_id = mast_proto::external_run_id(&item_id, &args.run_tag);
        let operation_id = context.operation_id_or_derived(arguments, || {
            let stamp = context.row_stamp(
                mast_doc::work_outline::KIND_EXTERNAL_RUNS,
                &run_id,
                "updatedAt",
            );
            Ok(agent_tools::derived_idempotency_key(
                tools::EXTERNAL_RUN_UPSERT,
                &[&item_id, &args.run_tag, &arguments.to_string(), &stamp],
            ))
        })?;
        let mutation = WorkOutlineMutation::UpsertExternalRun(mast_proto::UpsertExternalRunParams {
            work_item_id: item_id.clone(),
            run_tag: args.run_tag.clone(),
            kind: non_empty(args.kind),
            codespace_name: non_empty(args.codespace_name),
            display_name: non_empty(args.display_name),
            provider: non_empty(args.provider),
            session_id: non_empty(args.session_id),
            branch: non_empty(args.branch),
            owner_chat_id: non_empty(args.owner_chat_id),
            expected_alive: args.expected_alive,
            outcome,
            reopen: args.reopen,
            operation_id,
        });
        self.apply(context, &mutation)?;
        Ok(json!({ "runId": run_id, "workItemId": item_id, "runTag": args.run_tag }))
    }

    /// Read-only: the runs recorded on an item and its descendants. Ended runs
    /// are left out unless `includeEnded` is set.
    fn external_run_list(
        &self,
        context: &CallContext,
        arguments: &Value,
    ) -> Result<Value, AgentToolError> {
        let args: ExternalRunListArgs = parse_args(arguments)?;
        let named = non_empty(args.work_item_id)
            .map(|id| self.resolve_work_item_id(context, &id))
            .transpose()?;
        // A Chat with no item lists the runs of any item of its Space it names.
        let root = context.read_root(named.as_deref(), "listing external runs")?;
        let target = named.unwrap_or_else(|| root.clone());
        let snapshot = self.work_outline.snapshot(&context.grant.space_id);
        if snapshot.item(&target).is_none() || !in_agent_scope(&snapshot, &root, &target) {
            return Err(WorkOutlineError::unauthorized(
                "Agents may only list runs on their own work item, its descendants, and their project",
            )
            .into());
        }
        let Some(detail) = ObservedDetail::from_arg(args.observed.as_ref()) else {
            return Err(AgentToolError::invalid("observed must be true, false or \"full\""));
        };
        let runs: Vec<&mast_proto::ExternalRunView> = snapshot
            .external_runs
            .iter()
            .filter(|run| snapshot.is_within(&target, &run.work_item_id))
            .filter(|run| args.include_ended || run.ended_at.is_none())
            .collect();
        let mut reply = json!({ "workItemId": target, "runs": runs });
        if detail != ObservedDetail::Off {
            let runs_service = lock(&self.external_runs).clone();
            let observed = runs_service.map(|service| service.observed(&context.grant.space_id));
            external_run_observed::attach(&mut reply, &runs, observed.as_ref(), detail, chrono::Utc::now().timestamp());
        }
        Ok(reply)
    }

    fn associate_current_chat(
        &self,
        context: &CallContext,
        arguments: &Value,
    ) -> Result<Value, AgentToolError> {
        let mut args: AssociateArgs = parse_args(arguments)?;
        args.work_item_id = self.resolve_work_item_id(context, &args.work_item_id)?;
        let operation_id = context.operation_id_or_derived(arguments, || {
            let assigned = context.row_stamp(
                mast_doc::work_outline::KIND_WORK_ITEM_CHAT_ASSIGNMENTS,
                &context.grant.chat_id,
                "assignedAt",
            );
            Ok(agent_tools::derived_idempotency_key(
                tools::ASSOCIATE_CURRENT_CHAT,
                &[&context.grant.chat_id, &args.work_item_id, &assigned],
            ))
        })?;
        let mutation = WorkOutlineMutation::AssignChatToWorkItem(AssignChatToWorkItemParams {
            chat_id: context.grant.chat_id.clone(),
            work_item_id: args.work_item_id.clone(),
            operation_id,
        });
        self.apply(context, &mutation)?;
        Ok(json!({ "chatId": context.grant.chat_id, "workItemId": args.work_item_id }))
    }

    fn apply_container_template(
        &self,
        context: &CallContext,
        arguments: &Value,
    ) -> Result<Value, AgentToolError> {
        let mut args: AssociateArgs = parse_args(arguments)?;
        args.work_item_id = self.resolve_work_item_id(context, &args.work_item_id)?;
        let target = args.work_item_id;
        let operation_id = context.operation_id_or_derived(arguments, || {
            let updated = context.row_stamp(
                mast_doc::work_outline::KIND_WORK_ITEMS,
                &target,
                "updatedAt",
            );
            Ok(agent_tools::derived_idempotency_key(
                tools::APPLY_CONTAINER_TEMPLATE,
                &[&target, &updated],
            ))
        })?;
        let mutation = WorkOutlineMutation::ApplyContainerTemplate(
            mast_proto::work_outline_container_templates::ApplyContainerTemplateParams {
                operation_id,
                space_id: context.grant.space_id.clone(),
                work_item_id: target.clone(),
            },
        );
        self.apply(context, &mutation)?;
        Ok(json!({ "workItemId": target, "applied": true }))
    }

    fn set_status(
        &self,
        context: &CallContext,
        arguments: &Value,
    ) -> Result<Value, AgentToolError> {
        let args: SetStatusArgs = parse_args(arguments)?;
        let status = match args.status.as_deref().map(str::trim) {
            Some("active") => Some(WorkItemStatus::Active),
            Some("completed") => Some(WorkItemStatus::Completed),
            None => None,
            Some(other) => {
                return Err(AgentToolError::invalid(format!(
                    "status must be active or completed, not {other:?}"
                )));
            }
        };
        let target = match non_empty(args.work_item_id) {
            Some(id) => self.resolve_work_item_id(context, &id)?,
            None => context.require_item("changing status")?,
        };
        if lock(&self.review_dispatch).as_ref()
            .is_some_and(|dispatch| dispatch.is_reviewer_for(&target, &context.grant.chat_id))
        {
            return Err(WorkOutlineError::unauthorized(
                "A dispatched reviewer cannot change the status of the item it reviews. \
                 Report your findings to the parent chat with report_to_parent.",
            ).into());
        }
        // A Reviewer or Verifier checks its item and reports; the role it
        // reports to decides the status, of the item and of anything under it.
        if let Some(role) = self.workspace.standing_role_of_chat(&context.grant.chat_id)
            && role.role.is_check_role()
            && in_subtree(&self.work_outline.snapshot(&context.grant.space_id), &role.scope_item_id, &target)
        {
            return Err(WorkOutlineError::unauthorized(format!(
                "A {} cannot change the status of the item it checks. \
                 Report your verdict to the parent chat with report_to_parent.",
                crate::coordination_tier::check_role_name(role.role),
            )).into());
        }
        if context.admin_space.is_none() {
            let own_item = context.require_item("changing status")?;
            let snapshot = self.work_outline.snapshot(&context.grant.space_id);
            if !in_subtree(&snapshot, &own_item, &target) {
                let allowed = snapshot.items.iter().filter(|item| in_subtree(&snapshot, &own_item, &item.id)).map(|item| format!("{} ({})", item.title.replace(['\n', '\r'], " "), item.id)).collect::<Vec<_>>().join(", ");
                let target_title = snapshot.item(&target).map(|item| item.title.replace(['\n', '\r'], " ")).unwrap_or_else(|| "unknown".into());
                let own_title = snapshot.item(&own_item).map(|item| item.title.replace(['\n', '\r'], " ")).unwrap_or_else(|| "unknown".into());
                return Err(WorkOutlineError::unauthorized(format!("Cannot change {target_title} ({target}); your item is {own_title} ({own_item}); allowed subtree: {allowed}")).into());
            }
        }
        let waiting_changed = !args.waiting_until.is_unchanged() || !args.waiting_reason.is_unchanged();
        if status.is_none() && !waiting_changed {
            return Err(AgentToolError::invalid("Provide status or waitingUntil"));
        }
        // A waiting change derives per turn and the item's updatedAt: a
        // retry replays, but set, clear, set in one turn sets it again.
        let operation_id = if waiting_changed {
            let updated = context.row_stamp(mast_doc::work_outline::KIND_WORK_ITEMS, &target, "updatedAt");
            context.state_operation_id(tools::SET_STATUS, arguments, &[&target, &updated])?
        } else { context.operation_id_or_derived(arguments, || {
            let updated = context.row_stamp(
                mast_doc::work_outline::KIND_WORK_ITEMS,
                &target,
                "updatedAt",
            );
            Ok(agent_tools::derived_idempotency_key(
                tools::SET_STATUS,
                &[&target, args.status.as_deref().unwrap_or_default().trim(), &updated],
            ))
        })? };
        let waiting_on = match &args.waiting_reason {
            mast_proto::FieldPatch::Set(reason) => Some(reason.clone()),
            _ => None,
        };
        // `resolveOpenRequests` stays false: completing an item with open
        // requests fails (`openUserActionRequests`), never auto-resolves.
        let mutation = WorkOutlineMutation::UpdateWorkItem(UpdateWorkItemParams {
            work_item_id: target.clone(),
            changes: WorkItemChanges {
                status,
                waiting_until: args.waiting_until,
                waiting_reason: args.waiting_reason,
                ..WorkItemChanges::default()
            },
            operation_id,
        });
        self.apply(context, &mutation)?;
        let mut result = json!({ "workItemId": target, "status": status });
        if let Some(warning) = waiting_on
            .and_then(|reason| self.waiting_on_user_warning(&context.grant.space_id, &target, &reason))
        {
            result["warnings"] = json!([warning]);
        }
        Ok(result)
    }

    /// Advisory only, never a refusal: an item's waiting is a timed offload
    /// with a free-text reason, so the engine cannot know it is waiting on the
    /// user. When the reason names the user (a whole word: "user", "decision",
    /// "approval", "input"; "user-service" does not count) and neither the item
    /// nor anything under it has an open request, nothing shows the user that
    /// they are being waited on, so the worker is told to raise one.
    pub(crate) fn waiting_on_user_warning(
        &self,
        space_id: &str,
        item_id: &str,
        reason: &str,
    ) -> Option<String> {
        const WORDS: [&str; 4] = ["user", "decision", "approval", "input"];
        let names_user = reason.split_whitespace().any(|word| {
            let word = word.trim_matches(|c: char| !c.is_alphanumeric());
            let word = word
                .strip_suffix("'s")
                .or_else(|| word.strip_suffix("\u{2019}s"))
                .unwrap_or(word);
            WORDS.iter().any(|candidate| word.eq_ignore_ascii_case(candidate))
        });
        if !names_user {
            return None;
        }
        let snapshot = self.work_outline.snapshot(space_id);
        let open = snapshot
            .item(item_id)?
            .rollup
            .subtree_unresolved_user_action_count;
        (open == 0).then(|| {
            "The waiting reason names the user, but this item and its descendants have no open Required Action, so nothing shows the user they are being waited on. Raise one with work_outline_create_user_action_request.".to_owned()
        })
    }

    /// The generic request tool: it can never raise a rule proposal.
    fn create_user_action_request(
        &self,
        context: &CallContext,
        arguments: &Value,
    ) -> Result<Value, AgentToolError> {
        self.raise_user_action_request(context, arguments, ReservedCard::None)
    }

    /// Creates or updates a request. `card` is `RuleProposal` only for
    /// `propose_approval_rule`, the one caller allowed to use the reserved
    /// proposal marker and title.
    fn raise_user_action_request(
        &self,
        context: &CallContext,
        arguments: &Value,
        card: ReservedCard,
    ) -> Result<Value, AgentToolError> {
        let rule_proposal = card == ReservedCard::RuleProposal;
        if card != ReservedCard::Build
            && arguments.get("dedupeKey").or_else(|| arguments.get("dedupe_key")).and_then(Value::as_str)
                .is_some_and(|key| key.trim_start().starts_with(BUILD_APPROVAL_KEY_PREFIX))
        {
            return Err(AgentToolError::invalid("dedupeKeys starting with \"build:\" are reserved for build_enqueue approvals"));
        }
        if let Some(links) = arguments.get("links").and_then(Value::as_array) {
            for (index, link) in links.iter().enumerate() {
                if serde_json::from_value::<mast_proto::RequestLink>(link.clone()).is_err() {
                    let label = link
                        .get("label")
                        .and_then(Value::as_str)
                        .unwrap_or("<unlabeled>");
                    return Err(AgentToolError::invalid(format!(
                        "invalid link {index} '{label}'; allowed target types: artifact, file, diff, pr, chat, url; {}",
                        mast_proto::work_outline_user_actions::REQUEST_LINK_SHAPES
                    )));
                }
            }
        }
        let mut args: CreateUserActionRequestArgs = parse_args(arguments)?;
        if args.request.trim().is_empty() {
            return Err(AgentToolError::invalid("request is empty"));
        }
        if !rule_proposal
            && (args.dedupe_key.as_deref().is_some_and(|key| mast_proto::is_approval_rule_proposal_key(key.trim_start()))
                || mast_proto::is_reserved_request_text(&args.request))
        {
            return Err(AgentToolError::invalid(
                "The approval rule proposal title and dedupeKey are reserved; propose a rule with propose_approval_rule",
            ));
        }
        if args.links.len() > 8 || args.facts.len() > 8 {
            return Err(AgentToolError::invalid(
                "at most 8 links and 8 facts are allowed",
            ));
        }
        let mut warnings = Vec::new();
        let mut truncate = |value: &mut String, limit: usize, field: String| {
            if value.chars().count() > limit {
                *value = value.chars().take(limit - 1).chain(std::iter::once('…')).collect();
                warnings.push(format!("{field} truncated to {limit} characters"));
            }
        };
        for (index, fact) in args.facts.iter_mut().enumerate() {
            truncate(&mut fact.label, 40, format!("fact {index} label"));
            truncate(&mut fact.value, 120, format!("fact {index} value"));
        }
        for (index, link) in args.links.iter_mut().enumerate() {
            truncate(&mut link.label, 40, format!("link {index} label"));
        }
        let mut detail_truncated = false;
        if let Some(detail) = args.detail.as_mut() {
            const SUFFIX: &str = "… (full text in the chat)";
            let max = mast_proto::user_action_limits::MAX_REQUEST_INFO_CHARS;
            if detail.chars().count() > max {
                let keep = max - SUFFIX.chars().count();
                let cut = detail.char_indices().nth(keep).map_or(detail.len(), |(i, _)| i);
                detail.truncate(cut);
                detail.push_str(SUFFIX);
                detail_truncated = true;
                warnings.push(format!("detail truncated to {max} characters"));
            }
        }
        let snapshot = self.work_outline.snapshot(&context.grant.space_id);
        for link in &args.links {
            use mast_proto::RequestLinkTarget;
            let valid = link.label.chars().count() <= 40
                && match &link.target {
                    RequestLinkTarget::Artifact { id } => {
                        self.workspace.artifact(id).is_some_and(|artifact| {
                            // An artifact a paired device published (C52).
                            (artifact.archived_at.is_none()
                                && artifact.device_id != context.grant.device_id)
                            || artifact.archived_at.is_none()
                                && artifact.space_id == context.grant.space_id
                                && (context.admin_space.as_deref()
                                    == Some(artifact.space_id.as_str())
                                    || artifact.chat_id.as_deref()
                                        == Some(context.grant.chat_id.as_str())
                                    || artifact
                                        .chat_id
                                        .as_deref()
                                        .and_then(|id| self.workspace.chat(id).ok().flatten())
                                        .is_some_and(|chat| {
                                            chat.parent_chat_id.as_deref()
                                                == Some(context.grant.chat_id.as_str())
                                        })
                                    || artifact.work_item_id.as_deref().is_some_and(|item| {
                                        context.current_item_id().is_some_and(|root| {
                                            in_agent_scope(&snapshot, &root, item)
                                        })
                                    }))
                        })
                    }
                    RequestLinkTarget::Chat { id } => {
                        self.workspace.chat(id).ok().flatten().is_some_and(|chat| {
                            // A chat hosted on a paired device (C52).
                            (!chat.archived && chat.device_id != context.grant.device_id)
                            || chat.space_id.as_deref() == Some(context.grant.space_id.as_str())
                                && (context.admin_space.as_deref()
                                    == Some(context.grant.space_id.as_str())
                                    || id == &context.grant.chat_id
                                    || chat.parent_chat_id.as_deref()
                                        == Some(context.grant.chat_id.as_str())
                                    || context.current_item_id().is_some_and(|root| {
                                        snapshot.assignments.iter().any(|a| {
                                            a.chat_id == *id
                                                && a.work_item_id.as_deref().is_some_and(|item| {
                                                    in_agent_scope(&snapshot, &root, item)
                                                })
                                        })
                                    }))
                        })
                    }
                    RequestLinkTarget::File { path, line } => {
                        let path = std::path::Path::new(path);
                        !path
                            .components()
                            .any(|c| matches!(c, std::path::Component::ParentDir))
                            && *line != Some(0)
                            && (outside_workspace_file_link(path) || self
                                .workspace
                                .chat(&context.grant.chat_id)
                                .ok()
                                .flatten()
                                .and_then(|chat| chat.cwd)
                                .is_some_and(|cwd| {
                                    let root = std::path::Path::new(&cwd);
                                    let candidate = if path.is_absolute() {
                                        path.to_path_buf()
                                    } else {
                                        root.join(path)
                                    };
                                    root.canonicalize().ok().is_some_and(|root| {
                                        candidate
                                            .ancestors()
                                            .find_map(|ancestor| ancestor.canonicalize().ok())
                                            .is_some_and(|ancestor| ancestor.starts_with(root))
                                    })
                                }))
                    }
                    RequestLinkTarget::Diff { branch } => {
                        branch.as_ref().is_none_or(|b| !b.trim().is_empty())
                    }
                    RequestLinkTarget::Url { url } => {
                        reqwest::Url::parse(url)
                            .is_ok_and(|url| url.scheme() == "https" && url.host_str().is_some())
                            || is_mast_link(url)
                    }
                    RequestLinkTarget::Pr { url } => reqwest::Url::parse(url).is_ok_and(|url| {
                        let parts: Vec<_> =
                            url.path_segments().map(|p| p.collect()).unwrap_or_default();
                        url.scheme() == "https"
                            && match url.host_str() {
                                Some("github.com") => {
                                    parts.len() == 4
                                        && !parts[0].is_empty()
                                        && !parts[1].is_empty()
                                        && parts[2] == "pull"
                                        && parts[3].parse::<u64>().is_ok_and(|n| n > 0)
                                }
                                Some("gitlab.com") => {
                                    parts.len() >= 5
                                        && parts[..parts.len() - 3].iter().all(|p| !p.is_empty())
                                        && parts[parts.len() - 3] == "-"
                                        && parts[parts.len() - 2] == "merge_requests"
                                        && parts[parts.len() - 1]
                                            .parse::<u64>()
                                            .is_ok_and(|n| n > 0)
                                }
                                _ => false,
                            }
                    }),
                };
            if !valid {
                return Err(AgentToolError::invalid(format!(
                    "invalid link '{}'; allowed target types: artifact, file, diff, pr, chat, url \
                     ({REQUEST_LINK_TARGET_RULES}); {}",
                    link.label,
                    mast_proto::work_outline_user_actions::REQUEST_LINK_SHAPES
                )));
            }
        }
        // Requests are created on the Chat's own item, with the Chat as origin.
        let work_item_id = context.require_item("asking the user for an action")?;
        let explicit_operation = if arguments.get("idempotencyKey").or_else(|| arguments.get("idempotency_key")).and_then(Value::as_str).is_some_and(|key| !key.trim().is_empty()) {
            Some(context.operation_id(arguments)?)
        } else { None };
        let replay = explicit_operation.as_ref().is_some_and(|id| self.work_outline.operation_was_applied(id));
        // A plan approval belongs to the artifact, even when the caller changes
        // its own dedupe key on a later revision.
        let lower_request = args.request.to_ascii_lowercase();
        // Rule proposals and Codespace operations can refer to a plan without asking to approve it.
        // An engine build card is never one, whatever its command mentions.
        let is_plan_approval = card == ReservedCard::None
            && !args
                .dedupe_key
                .as_deref()
                .is_some_and(is_codespace_approval_key)
            && (lower_request.starts_with("approve plan")
                || lower_request.starts_with("approve the plan")
                || (args.kind == Some(mast_proto::UserActionKind::Approve)
                    && (args.links.iter().any(|link| matches!(link.target, mast_proto::RequestLinkTarget::Artifact { .. }))
                        || args.detail.as_deref().is_some_and(|detail| !mast_proto::artifacts::artifact_links(detail).is_empty()))));
        let mut approval_plan_id = None;
        if is_plan_approval {
            let linked: Vec<String> = args.links.iter().filter_map(|link| match &link.target {
                mast_proto::RequestLinkTarget::Artifact { id } => Some(id.clone()),
                _ => None,
            }).chain(args.detail.as_deref().into_iter().flat_map(mast_proto::artifacts::artifact_links).map(|link| link.target)).collect();
            let plans: Vec<_> = self.workspace.artifacts_of_space(&context.grant.space_id).into_iter()
                .filter(|artifact| artifact.work_item_id.as_deref() == Some(work_item_id.as_str())
                    && artifact.archived_at.is_none()
                    && (artifact.pinned_as_plan || artifact.role.as_deref() == Some("plan")))
                .filter(|artifact| if linked.is_empty() { artifact.pinned_as_plan } else { linked.contains(&artifact.id) })
                .collect();
            if let [plan] = plans.as_slice() {
                approval_plan_id = Some(plan.id.clone());
                args.kind = Some(mast_proto::UserActionKind::Approve);
                args.dedupe_key = Some(crate::artifact_questions::approval_key(&plan.id));
                args.detail = Some(crate::artifact_questions::approval_info(args.detail.as_deref(), plan));
                if args.links.len() < 8 && !args.links.iter().any(|link| matches!(&link.target, mast_proto::RequestLinkTarget::Artifact { id } if id == &plan.id)) {
                    args.links.push(mast_proto::RequestLink { label: "Plan".to_owned(), target: mast_proto::RequestLinkTarget::Artifact { id: plan.id.clone() } });
                }
                if !replay && let Some(artifacts) = lock(&self.artifacts).clone() {
                    crate::artifact_questions::ArtifactQuestionSync::new(artifacts).reconcile(&plan.id);
                }
            }
        }
        let snapshot = self.work_outline.snapshot(&context.grant.space_id);
        if !replay && let Some(plan_id) = &approval_plan_id {
            let key = crate::artifact_questions::approval_key(plan_id);
            if snapshot.user_action_requests.iter().any(|r| r.is_unresolved() && r.work_item_id == work_item_id
                && r.dedupe_key.as_deref() == Some(key.as_str()) && r.chat_id != context.grant.chat_id) {
                return Err(AgentToolError::invalid("The plan card belongs to its current publishing chat"));
            }
        }
        // A `dedupeKey` stands in for a missing `idempotencyKey`; without
        // either, a retry could duplicate the request.
        let operation_id = match non_empty(args.dedupe_key.clone()) {
            Some(dedupe_key) => context.operation_id_or_derived(arguments, || {
                // A repeat while the request is open replays it (same id);
                // once it is resolved, asking again is a new request.
                let resolved = self
                    .work_outline
                    .snapshot(&context.grant.space_id)
                    .user_action_requests
                    .iter()
                    .filter(|r| {
                        r.work_item_id == work_item_id
                            && r.dedupe_key.as_deref() == Some(dedupe_key.as_str())
                            && !r.deduped
                            && !r.is_open()
                    })
                    .count()
                    .to_string();
                let kind = serde_json::to_string(&args.kind).unwrap_or_default();
                let priority = serde_json::to_string(&args.priority).unwrap_or_default();
                let links = serde_json::to_string(&args.links).unwrap_or_default();
                let facts = serde_json::to_string(&args.facts).unwrap_or_default();
                let options = serde_json::to_string(&args.options).unwrap_or_default();
                let mut inputs = vec![
                    work_item_id.as_str(),
                    dedupe_key.as_str(),
                    args.request.as_str(),
                    args.detail.as_deref().unwrap_or_default(),
                    kind.as_str(),
                    priority.as_str(),
                    resolved.as_str(),
                ];
                // Preserve derived keys for requests created before links and facts existed.
                if !args.links.is_empty() || !args.facts.is_empty() {
                    inputs.extend([links.as_str(), facts.as_str()]);
                }
                if !args.options.is_empty() { inputs.push(options.as_str()); }
                Ok(agent_tools::derived_idempotency_key(
                    tools::CREATE_USER_ACTION_REQUEST,
                    &inputs,
                ))
            })?,
            None => context.operation_id(arguments)?,
        };
        let request = CreateUserActionRequestParams {
                options: args.options,
                links: args.links,
                facts: args.facts,
                kind: args.kind.or_else(|| {
                    args.dedupe_key
                        .as_deref()
                        .filter(|key| key.starts_with("artopt:"))
                        .map(|_| mast_proto::work_outline_user_actions::UserActionKind::Choose)
                }),
                priority: args.priority,
                work_item_id: work_item_id.clone(),
                origin: UserActionRequestOrigin {
                    kind: Default::default(),
                    chat_id: context.grant.chat_id.clone(),
                    message_id: non_empty(args.message_id),
                    tool_call_id: non_empty(args.tool_call_id),
                },
                text: args.request,
                info: non_empty(args.detail),
                dedupe_key: non_empty(args.dedupe_key),
                operation_id,
            };
        if replay {
            let mut variants = vec![request.clone()];
            if let Some(plan) = approval_plan_id.as_ref().and_then(|id| self.workspace.artifact(id)) {
                for revision in &plan.revisions {
                    if revision.id == plan.current_revision { continue; }
                    let mut prior = request.clone();
                    if let Some(info) = prior.info.as_mut() {
                        *info = info.lines().map(|line| if line.starts_with("Plan revision: ") {
                            format!("Plan revision: {}", revision.id)
                        } else { line.to_owned() }).collect::<Vec<_>>().join("\n");
                    }
                    variants.push(prior);
                }
            }
            let mut result = None;
            let mut error = None;
            for candidate in variants {
                match self.apply(context, &WorkOutlineMutation::CreateUserActionRequest(candidate.clone())) {
                    Ok(reply) => { result = Some(reply); break; }
                    Err(failure) => error = Some(failure),
                }
                for target in snapshot.user_action_requests.iter().filter(|r| r.work_item_id == work_item_id && r.dedupe_key == request.dedupe_key) {
                    if let Ok(reply) = self.apply(context, &WorkOutlineMutation::UpdateUserActionRequest(mast_proto::UpdateUserActionRequestParams {
                        user_action_request_id: target.id.clone(), request: candidate.clone(),
                    })) { result = Some(reply); break; }
                }
                if result.is_some() { break; }
            }
            let result = result.ok_or_else(|| error.expect("a replay always has an input"))?;
            return Ok(json!({"userActionRequestId":result.user_action_request_id, "workItemId":work_item_id, "warnings":warnings, "detailTruncated": detail_truncated}));
        }
        let existing = request.dedupe_key.as_ref().and_then(|key| {
            snapshot.user_action_requests.iter().find(|r| r.is_unresolved()
                && r.work_item_id == work_item_id && r.chat_id == context.grant.chat_id
                && r.dedupe_key.as_ref() == Some(key))
        });
        let mutation = if let Some(existing) = existing {
            let explicit_key = arguments.get("idempotencyKey").or_else(|| arguments.get("idempotency_key")).is_some();
            if existing.text == request.text && existing.info == request.info
                && existing.links == request.links && existing.facts == request.facts
                && existing.options == request.options && existing.kind == Some(request.kind.unwrap_or_default())
                && existing.priority == request.priority && !explicit_key {
                return Ok(json!({"userActionRequestId": existing.id, "workItemId": work_item_id, "warnings": warnings, "detailTruncated": detail_truncated}));
            }
            let mut request = request;
            if !explicit_key {
                request.operation_id = uuid::Uuid::new_v4().simple().to_string();
            }
            if explicit_key && mast_proto::work_outline::derive_id(&request.operation_id, mast_proto::work_outline::roles::REQUEST) == existing.id {
                WorkOutlineMutation::CreateUserActionRequest(request)
            } else {
                WorkOutlineMutation::UpdateUserActionRequest(mast_proto::UpdateUserActionRequestParams {
                    user_action_request_id: existing.id.clone(), request,
                })
            }
        } else {
            WorkOutlineMutation::CreateUserActionRequest(request)
        };
        let reply = self.apply(context, &mutation)?;
        if let Some(plan_id) = approval_plan_id
            && let Some(artifacts) = lock(&self.artifacts).clone() {
            crate::artifact_questions::ArtifactQuestionSync::new(artifacts).reconcile(&plan_id);
        }
        Ok(json!({
            "userActionRequestId": reply.user_action_request_id,
            "workItemId": work_item_id,
            "warnings": warnings,
            "detailTruncated": detail_truncated,
        }))
    }

    fn get_user_action_request(
        &self,
        context: &CallContext,
        arguments: &Value,
    ) -> Result<Value, AgentToolError> {
        let id = arguments
            .get("requestId")
            .and_then(Value::as_str)
            .filter(|s| !s.trim().is_empty())
            .ok_or_else(|| AgentToolError::invalid("requestId is required"))?;
        let id = self.resolve_request_id(context, id)?;
        let snapshot = self.work_outline.snapshot(&context.grant.space_id);
        let request = snapshot
            .user_action_requests
            .iter()
            .find(|r| r.id == id)
            .ok_or_else(|| {
                WorkOutlineError::new(
                    mast_proto::work_outline::WorkOutlineErrorCode::NotFound,
                    "Request not found",
                )
            })?;
        let origin = self.workspace.chat(&request.chat_id).ok().flatten();
        let allowed = context.admin_space.as_deref() == Some(request.space_id.as_str())
            || request.chat_id == context.grant.chat_id
            || origin.as_ref().is_some_and(|c| {
                c.parent_chat_id.as_deref() == Some(context.grant.chat_id.as_str())
            })
            || context
                .current_item_id()
                .is_some_and(|id| in_agent_scope(&snapshot, &id, &request.work_item_id));
        if !allowed {
            return Err(WorkOutlineError::unauthorized("Request is outside your scope").into());
        }
        Ok(json!({"request": request}))
    }

    fn resolve_user_action_request(
        &self,
        context: &CallContext,
        arguments: &Value,
    ) -> Result<Value, AgentToolError> {
        let mut args: ResolveUserActionRequestArgs = parse_args(arguments)?;
        if args.user_action_request_id.trim().is_empty() {
            return Err(AgentToolError::invalid("userActionRequestId is empty"));
        }
        args.user_action_request_id = self.resolve_request_id(context, &args.user_action_request_id)?;
        // Resolving is terminal, so the request id alone identifies the change.
        let operation_id = context.operation_id_or_derived(arguments, || {
            Ok(agent_tools::derived_idempotency_key(
                tools::RESOLVE_USER_ACTION_REQUEST,
                &[args.user_action_request_id.trim()],
            ))
        })?;
        let mutation =
            WorkOutlineMutation::ResolveUserActionRequest(ResolveUserActionRequestParams {
                outcome: args.outcome,
                values: None,
                via: Some("agent".into()),
                user_action_request_id: args.user_action_request_id.clone(),
                note: attributed_note(context, non_empty(args.resolution)),
                answer: None,
                operation_id,
            });
        self.apply(context, &mutation)?;
        // `resolved` is read back from the row, never assumed from the call
        // succeeding: a mutation that wrote nothing must not report success.
        let resolved = self
            .workspace
            .registry_row(
                mast_doc::work_outline::KIND_USER_ACTION_REQUESTS,
                &args.user_action_request_id,
            )
            .and_then(|row| {
                row.fields
                    .get("state")
                    .and_then(Value::as_str)
                    .map(str::to_owned)
            })
            .is_some_and(|state| state == "resolved");
        if !resolved {
            return Err(WorkOutlineError::new(
                mast_proto::work_outline::WorkOutlineErrorCode::OperationConflict,
                "the request is still open after the resolve; nothing was changed",
            )
            .into());
        }
        Ok(json!({ "userActionRequestId": args.user_action_request_id, "resolved": true }))
    }

    /// `answer_user_action_request`: carry the human's own chat message to a
    /// request. The caller supplies only pointers; the engine reads the
    /// message from the caller's own transcript and requires it to be a
    /// user-role message the human typed (not an agent relay, a Mast system
    /// or wake message, or an assistant reply) created after the request.
    /// Then, like Required Actions' Reply & resolve, it delivers
    /// `Re: "<request>": <message>` to the request's origin Chat as a user
    /// message and resolves the request, recording the answer (text, source
    /// Chat and message) as the user's. Delivery comes first, so a failure
    /// leaves the request open; a replay of the same key never delivers twice.
    /// `chat_project_scope_chats`: the Chats on items inside the caller's
    /// project, or the caller's own item subtree when outside a project.
    fn project_scope_chats(&self, context: &CallContext, arguments: &Value) -> Value {
        // The Mast Manager's message pre-check, on the live designation.
        // Every other caller is let through: its reach is unchanged. The
        // engine checks again where the message is queued.
        if let Some(target) = arguments["mastManagerMessageTo"].as_str() {
            return match crate::mast_manager_authority::refuse_send(
                &self.workspace,
                self.tokens.personal_assistant(),
                &context.grant.chat_id,
                target,
            ) {
                Ok(()) => json!({ "allowed": true }),
                Err(reason) => json!({ "allowed": false, "reason": reason }),
            };
        }
        // Message reach also includes children and administrative scope. The
        // Auto exception needs an actual shared project, including when two
        // independently managed projects happen to share a Space.
        if let Some(target) = arguments["sameProjectAsChatId"].as_str() {
            let Some(caller_item) = context.current_item_id() else {
                return json!({ "sameProject": false });
            };
            let space = &context.grant.space_id;
            let target_item = self.workspace.chat_assigned_work_item(target, space);
            let snapshot = self.work_outline.snapshot(space);
            let caller_project = snapshot.project_root(&caller_item).map(|item| &item.id);
            let target_project = target_item.as_deref()
                .and_then(|item| snapshot.project_root(item))
                .map(|item| &item.id);
            return json!({ "sameProject": caller_project.is_some() && caller_project == target_project });
        }
        // A Lead sees its own subtree, never the whole project: the chats on
        // items inside its item, and every chat below it in the chat tree.
        let lead = matches!(
            self.catalog_role(context),
            Some(mast_proto::AgentRoleProfile::Lead | mast_proto::AgentRoleProfile::Coordinator)
        );
        let mut chat_ids: Vec<String> = context
            .current_item_id()
            .map(|root| {
                let snapshot = self.work_outline.snapshot(&context.grant.space_id);
                let project = if lead {
                    root
                } else {
                    snapshot.project_root(&root).map(|item| item.id.clone()).unwrap_or(root)
                };
                snapshot
                        .assignments
                        .iter()
                        .filter(|a| {
                            a.work_item_id
                                .as_deref()
                                .is_some_and(|item| snapshot.is_within(&project, item))
                        })
                        .map(|a| a.chat_id.clone())
                        .collect()
            })
            .unwrap_or_default();
        if lead {
            let chats = self.workspace.read_chats().unwrap_or_default();
            let mut frontier = vec![context.grant.chat_id.clone()];
            while let Some(parent) = frontier.pop() {
                for chat in chats.iter().filter(|chat| chat.parent_chat_id.as_deref() == Some(parent.as_str())) {
                    if chat.id != context.grant.chat_id && !chat_ids.contains(&chat.id) {
                        chat_ids.push(chat.id.clone());
                        frontier.push(chat.id.clone());
                    }
                }
            }
        }
        let mut handoff_sources = Vec::new();
        let mut cursor = context.grant.chat_id.clone();
        while let Some(source) = self
            .workspace
            .registry_row(mast_doc::KIND_CHATS, &cursor)
            .filter(|row| !row.deleted)
            .and_then(|row| {
                row.fields
                    .get("orchestratorHandOff")?
                    .get("fromChatId")?
                    .as_str()
                    .map(str::to_owned)
            })
        {
            if !chat_ids.contains(&source)
                || handoff_sources.contains(&source)
                || source == context.grant.chat_id
            {
                break;
            }
            handoff_sources.push(source.clone());
            cursor = source;
        }
        json!({
            "chatIds": chat_ids,
            "handoffSourceChatIds": handoff_sources,
            "managerChatIds": self.manager_scope_chats(context),
            "enclosingManagerChatIds": self.enclosing_manager_chats(context),
        })
    }

    /// The chats a project Manager may message and read above its own
    /// project: the current holder of the Manager role of every project that
    /// strictly encloses it, the Space's enabled Space Manager, and its own
    /// parent chat. Read live from the role registry, so a hand-off successor
    /// is in and a superseded holder is out. Empty for anyone but a Manager.
    /// Only message and read reach use it; archive and control reach never do.
    fn enclosing_manager_chats(&self, context: &CallContext) -> Vec<String> {
        let Some(root) = context.manager_scope.as_deref() else {
            return Vec::new();
        };
        let space = &context.grant.space_id;
        let snapshot = self.work_outline.snapshot(space);
        let mut chats: Vec<String> = self
            .workspace
            .standing_roles()
            .into_iter()
            .filter(|role| match role.role {
                mast_proto::StandingRoleKind::Manager => {
                    role.scope_item_id != root && snapshot.is_within(&role.scope_item_id, root)
                }
                mast_proto::StandingRoleKind::SpaceManager => {
                    role.is_enabled_space_manager() && role.scope_item_id == *space
                }
                _ => false,
            })
            .filter_map(|role| role.current_chat_id)
            .collect();
        chats.extend(
            self.workspace
                .chat(&context.grant.chat_id)
                .ok()
                .flatten()
                .and_then(|chat| chat.parent_chat_id),
        );
        chats.retain(|id| *id != context.grant.chat_id);
        chats.sort();
        chats.dedup();
        chats
    }

    /// Every chat assigned inside the caller's managed project, or that held a
    /// standing role scoped inside it (live or archived, never the caller), or none when the caller manages nothing.
    fn manager_scope_chats(&self, context: &CallContext) -> Vec<String> {
        let Some(root) = context.role_scope.as_deref() else {
            return Vec::new();
        };
        let snapshot = self.work_outline.snapshot(&context.grant.space_id);
        let mut chats: Vec<String> = snapshot
            .assignments
            .iter()
            .filter(|a| a.work_item_id.as_deref().is_some_and(|item| snapshot.is_within(root, item)))
            .map(|a| a.chat_id.clone())
            .collect();
        // Every chat that held a role scoped inside the project, so the
        // manager's own predecessors stay readable (they are archived and
        // may no longer be assigned).
        for role in self.workspace.standing_roles() {
            if snapshot.is_within(root, &role.scope_item_id) {
                chats.extend(role.chain.iter().cloned());
            }
        }
        // An item role also reaches every chat below it in the chat tree and its
        // own parent, never a sibling role's subtree.
        let item_role = self
            .workspace
            .standing_role_of_chat(&context.grant.chat_id)
            .is_some_and(|role| crate::coordination_tier::is_item_role(role.role));
        if item_role {
            let all = self.workspace.read_chats().unwrap_or_default();
            let mut frontier = vec![context.grant.chat_id.clone()];
            while let Some(parent) = frontier.pop() {
                for chat in all.iter().filter(|c| c.parent_chat_id.as_deref() == Some(parent.as_str())) {
                    if !chats.contains(&chat.id) {
                        chats.push(chat.id.clone());
                        frontier.push(chat.id.clone());
                    }
                }
            }
            chats.extend(all.iter().find(|c| c.id == context.grant.chat_id).and_then(|c| c.parent_chat_id.clone()));
        }
        chats.retain(|id| *id != context.grant.chat_id);
        chats.sort();
        chats.dedup();
        chats
    }

    fn answer_user_action_request(
        &self,
        context: &CallContext,
        arguments: &Value,
    ) -> Result<Value, AgentToolError> {
        let args: AnswerUserActionRequestArgs = parse_args(arguments)?;
        let request_id = self.resolve_request_id(context, &args.request_id)?;
        let message_id = args.user_message_id.trim().to_owned();
        if request_id.is_empty() {
            return Err(AgentToolError::invalid("requestId is empty"));
        }
        if message_id.is_empty() {
            return Err(AgentToolError::invalid("userMessageId is empty"));
        }
        let operation_id = context.operation_id(arguments)?;
        let ledger_key = format!("answer-user-action:{operation_id}");
        let ledger = |e: crate::EngineError| AgentToolError::invalid(e.to_string());
        let caller = &context.grant.chat_id;
        let snapshot = self.work_outline.snapshot(&context.grant.space_id);
        let request = snapshot
            .user_action_requests
            .iter()
            .find(|r| r.id == request_id)
            .ok_or_else(|| {
                WorkOutlineError::new(
                    mast_proto::work_outline::WorkOutlineErrorCode::NotFound,
                    "Request not found",
                )
            })?;
        let delivered_before = self.workspace.ledger_holds(&ledger_key);
        if !request.is_open() && !delivered_before {
            return Err(AgentToolError::invalid(
                "the request is already resolved; nothing was changed",
            ));
        }
        // Reach: the request's origin Chat is the caller or one it created, or
        // the request sits in the caller's item subtree or project scope.
        let origin_chat = (!request.chat_id.is_empty())
            .then(|| self.workspace.chat(&request.chat_id).ok().flatten())
            .flatten();
        let admin = context.admin_space.as_deref() == Some(request.space_id.as_str());
        let own_item = match context.current_item_id() {
            Some(item) => item,
            None if admin => request.work_item_id.clone(),
            None => context.require_item("answering a request")?,
        };
        let reaches = admin
            || request.chat_id == *caller
            || origin_chat
                .as_ref()
                .is_some_and(|c| c.parent_chat_id.as_deref() == Some(caller.as_str()))
            || in_agent_scope(&snapshot, &own_item, &request.work_item_id);
        if !reaches {
            return Err(WorkOutlineError::unauthorized(
                "Agents may only answer requests of their own chat, a chat they created, or \
                 items in their own item's subtree or project",
            )
            .into());
        }
        // The message, from the caller's own transcript.
        let doc_host = self.doc_host.as_ref().ok_or_else(|| {
            AgentToolError::refused(AgentToolErrorCode::Unsupported, "no chat host")
        })?;
        let entries = doc_host
            .open(caller)
            .map_err(|e| AgentToolError::invalid(e.to_string()))?
            .doc()
            .read_entries()
            .map_err(|e| AgentToolError::invalid(e.to_string()))?;
        let entry = entries.iter().find(|e| e.id == message_id).ok_or_else(|| {
            AgentToolError::invalid(
                "userMessageId is not a message in this chat (read_chat on yourself lists ids)",
            )
        })?;
        let text = match entry.role {
            mast_doc::MessageRole::User => entry
                .parts
                .iter()
                .filter_map(|part| match part {
                    mast_doc::MessagePart::Text { text, .. } => Some(text.as_str()),
                    _ => None,
                })
                .collect::<Vec<_>>()
                .join("\n\n"),
            mast_doc::MessageRole::Assistant => {
                return Err(AgentToolError::invalid(
                    "userMessageId is an assistant message; only a message the user typed counts",
                ));
            }
            mast_doc::MessageRole::System => {
                return Err(AgentToolError::invalid(
                    "userMessageId is a system message; only a message the user typed counts",
                ));
            }
        };
        let text = text.trim().to_owned();
        if text.is_empty() {
            return Err(AgentToolError::invalid("the user message has no text"));
        }
        if mast_proto::is_relayed_or_system_message(&text) {
            return Err(AgentToolError::invalid(
                "userMessageId is a message from an agent or Mast, not one the user typed; only \
                 their own words can answer a request. Ask them to reply in Required Actions.",
            ));
        }
        if entry.created_at <= request.created_at {
            return Err(AgentToolError::invalid(
                "the user message is older than the request, so it cannot answer it",
            ));
        }
        if text.chars().count() > mast_proto::user_action_limits::MAX_NOTE_CHARS {
            return Err(AgentToolError::invalid(format!(
                "the user message is longer than {} characters; ask the user to answer in \
                 Required Actions",
                mast_proto::user_action_limits::MAX_NOTE_CHARS
            )));
        }
        // Deliver as the user's reply, then record it.
        let mut delivered = false;
        if !delivered_before && let Some(origin) = origin_chat.as_ref() {
            doc_host
                .queue_user_authored_message(
                    &origin.id,
                    &mast_proto::user_reply_message(&request.text, &text),
                    Vec::new(),
                )
                .map_err(|e| AgentToolError::invalid(e.to_string()))?;
            delivered = true;
        }
        self.workspace.ledger_mark(&ledger_key).map_err(ledger)?;
        let mutation =
            WorkOutlineMutation::ResolveUserActionRequest(ResolveUserActionRequestParams {
                outcome: Some("answered".into()),
                values: None,
                via: Some("chat".into()),
                user_action_request_id: request_id.clone(),
                note: Some(text.clone()),
                answer: Some(mast_proto::UserActionAnswer {
                    chat_id: caller.clone(),
                    message_id: message_id.clone(),
                    text,
                }),
                operation_id,
            });
        self.apply(context, &mutation)?;
        let resolved = self
            .workspace
            .registry_row(
                mast_doc::work_outline::KIND_USER_ACTION_REQUESTS,
                &request_id,
            )
            .and_then(|row| {
                row.fields
                    .get("state")
                    .and_then(Value::as_str)
                    .map(str::to_owned)
            })
            .is_some_and(|state| state == "resolved");
        if !resolved {
            return Err(WorkOutlineError::new(
                mast_proto::work_outline::WorkOutlineErrorCode::OperationConflict,
                "the request is still open after the answer; nothing was changed",
            )
            .into());
        }
        Ok(json!({
            "userActionRequestId": request_id,
            "resolved": true,
            "answeredBy": "user",
            "delivered": delivered || delivered_before,
            "sourceChatId": caller,
            "sourceMessageId": message_id,
        }))
    }

    fn propose_approval_rule(&self, context: &CallContext, arguments: &Value) -> Result<Value, AgentToolError> {
        let label = arguments.get("label").and_then(Value::as_str).unwrap_or("").trim();
        if label.is_empty() || label.chars().count() > 100 || label.chars().any(char::is_control) || label.chars().any(crate::approval_commands::is_hidden) {
            return Err(AgentToolError::invalid("label must contain 1 to 100 printable characters, with no invisible or direction-changing ones"));
        }
        let prefix = arguments.get("argvPrefix").cloned().unwrap_or_else(|| json!([]));
        let Some(words) = prefix.as_array() else { return Err(AgentToolError::invalid("argvPrefix must be an array of strings")); };
        if words.iter().any(|word| word.as_str().is_none_or(str::is_empty)) { return Err(AgentToolError::invalid("argvPrefix must contain nonempty strings")); }
        let regex = arguments.get("commandRegex").and_then(Value::as_str).filter(|s| !s.is_empty());
        if words.is_empty() && regex.is_none() { return Err(AgentToolError::invalid("provide argvPrefix or commandRegex")); }
        let harness = arguments.get("harness").and_then(Value::as_str).unwrap_or("any");
        if !matches!(harness, "any" | "codex" | "claude-code") { return Err(AgentToolError::invalid("invalid harness")); }
        let cwd = arguments.get("cwdScope").and_then(Value::as_str);
        if cwd.is_some_and(|cwd| !std::path::Path::new(cwd).is_absolute()) { return Err(AgentToolError::invalid("cwdScope must be absolute")); }
        if arguments.get("environment").is_some() || arguments.get("constraints").is_some() || arguments.get("commandPolicy").is_some() {
            return Err(AgentToolError::invalid("Environment assignments can only be entered by the user in Space settings"));
        }
        let script = arguments.get("repositoryExecutable").and_then(Value::as_str);
        if arguments.get("repositoryExecutable").is_some() && script.is_none() {
            return Err(AgentToolError::invalid("repositoryExecutable must be a relative path"));
        }
        if let Some(path) = script
            && (!mast_proto::work_outline::repository_executable_path(path) || cwd.is_none()
                || regex.is_none_or(|pattern| !pattern.starts_with('^') || !pattern.ends_with('$') || mast_proto::work_outline::has_top_level_alternation(pattern))
                || words.first().and_then(Value::as_str).is_some_and(|word| word != path))
        {
            return Err(AgentToolError::invalid("A repository executable requires a relative path, checkout scope, and anchored command regex"));
        }
        // Before the card exists: a card whose proposal cannot be recorded could never be accepted.
        self.workspace.approval_proposals().ready().map_err(AgentToolError::invalid)?;
        let mut rule = json!({"label": label, "harness": harness, "argvPrefix": prefix, "commandRegex": regex, "cwdScope": cwd});
        let mut description = None;
        if let Some(path) = script {
            let Some(found) = crate::approval_commands::describe_repository_executable(cwd.unwrap_or_default(), path) else {
                return Err(AgentToolError::invalid("repositoryExecutable must be an executable file inside cwdScope, at most 1 MiB"));
            };
            rule["repositoryExecutable"] = json!(path);
            rule["sha256"] = json!(found.sha256);
            description = Some(found);
        }
        let rationale = arguments.get("rationale").and_then(Value::as_str).unwrap_or("");
        let detail = crate::approval_commands::proposal_detail(&rule, description.as_ref(), rationale, mast_proto::user_action_limits::MAX_REQUEST_INFO_CHARS)
            .map_err(AgentToolError::invalid)?;
        // The marker is the request's `dedupeKey`, keyed by the proposing chat and the rule's
        // identity (not its digest): the same chat proposing the same rule again after the script
        // changed updates its one open card, and another chat's proposal is its own visible card.
        let argv = prefix.to_string();
        let identity = [context.grant.chat_id.as_str(), label, harness, argv.as_str(), regex.unwrap_or(""), cwd.unwrap_or(""), script.unwrap_or("")].join("\u{1f}");
        let marker = {
            use sha2::Digest as _;
            let digest: String = sha2::Sha256::digest(identity.as_bytes()).iter().map(|byte| format!("{byte:02x}")).collect();
            format!("{}{}", mast_proto::APPROVAL_RULE_PROPOSAL_DEDUPE_PREFIX, &digest[..32])
        };
        let mut request = json!({
            "request": format!("{}{label}", mast_proto::APPROVAL_RULE_PROPOSAL_TEXT_PREFIX), "detail": detail, "kind": "approve",
            "dedupeKey": marker,
        });
        if let Some(key) = arguments.get("idempotencyKey").filter(|key| key.as_str().is_some_and(|key| !key.trim().is_empty())) {
            request["idempotencyKey"] = key.clone();
        }
        // A call that replays an earlier idempotency key leaves the first card as it was, so it
        // must not change the record of what that card proposes.
        let replayed = request.get("idempotencyKey").is_some() && context.operation_id(&request).is_ok_and(|id| self.work_outline.operation_was_applied(&id));
        let reply = self.raise_user_action_request(context, &request, ReservedCard::RuleProposal)?;
        // The host's record of what this card proposes: Accept saves a rule only if it matches.
        if let Some(request_id) = reply.get("userActionRequestId").and_then(Value::as_str).filter(|_| !replayed) {
            let harness = serde_json::from_value::<mast_proto::work_outline::ApprovalRuleHarness>(json!(harness))
                .map_err(|_| AgentToolError::invalid("invalid harness"))?;
            let argv: Vec<String> = words.iter().filter_map(|word| word.as_str().map(str::to_owned)).collect();
            let executable = script.map(|path| (path, description.as_ref().map(|found| found.sha256.as_str())));
            let fingerprint = crate::approval_proposals::fingerprint(label, harness, &argv, regex, cwd, executable, &[], false);
            let now_ms = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_or(0, |elapsed| elapsed.as_millis() as i64);
            self.workspace.approval_proposals().record(
                &mast_proto::work_outline::derive_id(request_id, "approval-rule"), &context.grant.space_id, &context.grant.chat_id, fingerprint, now_ms,
            ).map_err(AgentToolError::invalid)?;
        }
        Ok(reply)
    }

    fn propose_instruction(
        &self,
        context: &CallContext,
        arguments: &Value,
    ) -> Result<Value, AgentToolError> {
        let args: ProposeInstructionArgs = parse_args(arguments)?;
        let operation_id = context.operation_id(arguments)?;
        let action = match args.action.as_deref().map(str::trim).unwrap_or("add") {
            "add" | "" => ProposalAction::Add,
            "edit" => ProposalAction::Edit,
            "remove" => ProposalAction::Remove,
            other => {
                return Err(AgentToolError::invalid(format!(
                    "action must be add, edit, or remove, not {other:?}"
                )));
            }
        };
        let instruction_id = non_empty(args.instruction_id);
        match action {
            ProposalAction::Add => {
                if args.text.trim().is_empty() {
                    return Err(AgentToolError::invalid("text is empty"));
                }
                if instruction_id.is_some() {
                    return Err(AgentToolError::invalid(
                        "instructionId is only for action edit or remove",
                    ));
                }
            }
            ProposalAction::Edit | ProposalAction::Remove => {
                if instruction_id.is_none() {
                    return Err(AgentToolError::invalid(
                        "instructionId is required for action edit or remove (see work_outline_read_current)",
                    ));
                }
                if action == ProposalAction::Edit && args.text.trim().is_empty() {
                    return Err(AgentToolError::invalid("text is empty"));
                }
                if action == ProposalAction::Remove && !args.text.is_empty() {
                    return Err(AgentToolError::invalid(
                        "a remove carries no text; give the reason in rationale",
                    ));
                }
            }
        }
        let item = context.require_item("proposing instructions")?;
        let target = match args.target.as_deref().map(str::trim).unwrap_or("item") {
            "item" => InstructionProposalTarget::work_item(item),
            "spaceRoot" => InstructionProposalTarget::space_root(),
            "childTemplate" => InstructionProposalTarget {
                scope: mast_proto::work_outline_user_actions::ProposalTargetScope::ChildTemplate,
                work_item_id: Some(item.clone()),
                container_work_item_id: non_empty(args.container_work_item_id).map(|id| self.resolve_work_item_id(context, &id)).transpose()?,
                rule_node_id: non_empty(args.rule_node_id),
                rule_instruction_id: None,
                rule_node_path: args.rule_node_path,
            },
            "parent" => match self
                .workspace
                .effective_work_item_parent(&context.grant.space_id, &item)
            {
                Some(parent) => InstructionProposalTarget::work_item(parent),
                None => {
                    return Err(WorkOutlineError::unauthorized(
                        "This Chat's work item has no parent; propose for the item or the \
                         Space root",
                    )
                    .into());
                }
            },
            other => {
                return Err(AgentToolError::invalid(format!(
                    "target must be item, parent, spaceRoot, or childTemplate, not {other:?}"
                )));
            }
        };
        let mutation =
            WorkOutlineMutation::ProposeWorkItemInstruction(ProposeWorkItemInstructionParams {
                space_id: Some(context.grant.space_id.clone()),
                target: target.clone(),
                origin: InstructionProposalOrigin {
                    chat_id: Some(context.grant.chat_id.clone()),
                    message_id: non_empty(args.message_id),
                    tool_call_id: non_empty(args.tool_call_id),
                },
                text: args.text,
                action,
                instruction_id: instruction_id.clone(),
                rationale: non_empty(args.rationale),
                supersedes_proposal_id: non_empty(args.supersedes_proposal_id),
                operation_id,
            });
        let reply = self.apply(context, &mutation)?;
        let snapshot = self.work_outline.snapshot(&context.grant.space_id);
        let resolved_target = snapshot.instruction_proposals.iter()
            .find(|proposal| Some(&proposal.id) == reply.proposal_id.as_ref())
            .map(|proposal| &proposal.target)
            .ok_or_else(|| AgentToolError::invalid("The proposed instruction could not be read back"))?;
        Ok(json!({
            "proposalId": reply.proposal_id,
            "action": action.as_str(),
            "instructionId": instruction_id,
            "target": resolved_target,
            "state": "pending",
            "note": "The user reviews the proposal; nothing changes until they accept it.",
        }))
    }

    /// Bind a `create_chat` idempotency key to its inputs: the first claim
    /// records the inputs hash durably; a later claim with the same hash is a
    /// replay, with another hash `operationConflict` (so a retry that changed
    /// its request never silently gets the old Chat back). A Chat created
    /// before claims existed adopts the hash of its first claim.
    /// The managed account an agent-originated child launch may use. `None`
    /// when no account was named. A named account is authorized only when it
    /// is the trusted pin of the caller's own chat for `harness`; anything else
    /// is refused, never replaced by the default login. Fails closed when the
    /// managed-account store or the sessions engine is not attached.
    fn authorized_child_account(
        &self,
        context: &CallContext,
        harness: Option<mast_proto::HarnessId>,
        requested: Option<&str>,
    ) -> Result<Option<String>, AgentToolError> {
        let Some(requested) = requested else {
            return Ok(None);
        };
        let requested = requested.trim();
        if requested.is_empty() {
            return Err(AgentToolError::invalid("accountId must name a managed account"));
        }
        let harness = harness.ok_or_else(|| AgentToolError::invalid("accountId needs a harness"))?;
        let assigned = lock(&self.sessions)
            .clone()
            .and_then(|sessions| sessions.chat_account_pin(&context.grant.chat_id, harness));
        if assigned.as_deref() == Some(requested) {
            Ok(Some(requested.to_owned()))
        } else {
            Err(AgentToolError::invalid(format!(
                "accountId is not the account this chat is assigned for {harness:?}; \
                 the chat was not started or reused"
            )))
        }
    }

    /// Whether `chat_id` is a chat on `harness` whose own trusted pin is
    /// `account`. An unknown chat, another harness, or no pin is `false`.
    fn chat_pinned_to(
        &self,
        context: &CallContext,
        chat_id: &str,
        harness: mast_proto::HarnessId,
        account: &str,
    ) -> bool {
        let on_harness = matches!(
            context.workspace.chat(chat_id),
            Ok(Some(chat)) if chat.config.as_ref().is_some_and(|c| c.harness == harness)
        );
        on_harness
            && lock(&self.sessions)
                .clone()
                .and_then(|sessions| sessions.chat_account_pin(chat_id, harness))
                .as_deref()
                == Some(account)
    }

    fn claim_child_chat(
        &self,
        context: &CallContext,
        arguments: &Value,
    ) -> Result<Value, AgentToolError> {
        let operation_id = context.operation_id(arguments)?;
        let mut args: ClaimChildArgs = parse_args(arguments)?;
        if args.first_turn
            && let Some(space_id) = args.space_id.as_deref()
        {
            crate::mast_manager_authority::refuse_new_chat(&self.workspace, self.tokens.personal_assistant(), &context.grant.chat_id, space_id)
                .map_err(|reason| AgentToolError::refused(AgentToolErrorCode::Forbidden, reason))?;
        }
        let hash = args.inputs_hash.trim();
        if hash.is_empty() || hash.len() > 128 || !hash.chars().all(|c| c.is_ascii_hexdigit()) {
            return Err(AgentToolError::invalid("inputsHash must be a hex digest"));
        }
        if let Some(legacy) = args.legacy_inputs_hash.as_deref().map(str::trim)
            && (legacy.is_empty() || legacy.len() > 128 || !legacy.chars().all(|c| c.is_ascii_hexdigit()))
        {
            return Err(AgentToolError::invalid("legacyInputsHash must be a hex digest"));
        }
        // An explicit account is refused before anything is claimed, and a
        // reuse candidate is kept only when its own trusted pin is that account.
        if let Some(account) = self.authorized_child_account(context, args.harness, args.account_id.as_deref())?
            && let (Some(candidate), Some(harness)) = (args.reuse_chat_id.clone(), args.harness)
            && !self.chat_pinned_to(context, &candidate, harness, &account)
        {
            args.reuse_chat_id = None;
            args.delivery_mode = None;
        }
        let (operation_key, inputs_key) = child_chat_ledger_keys(&operation_id, hash);
        let ledger = |e: crate::EngineError| AgentToolError::invalid(e.to_string());
        let _serial = lock(&self.child_claims);
        let selection_prefix = format!("agent-child-chat:reuse:{operation_id}:{hash}:");
        let selection_under = |prefix: &str| -> Result<Option<(String, String)>, AgentToolError> {
            let stored = self.workspace.ledger_find_prefix(prefix).map_err(ledger)?;
            Ok(stored.and_then(|value| value.strip_prefix(prefix)
                .and_then(|suffix| suffix.rsplit_once(':'))
                .map(|(chat, mode)| (chat.to_owned(), mode.to_owned()))))
        };
        let selection = || selection_under(&selection_prefix);
        let validate_posture = |chat_id: &str| -> Result<(), AgentToolError> {
            if args.requested_sandbox.is_none() && args.requested_auto_approve.is_none() {
                return Ok(());
            }
            let chat = self.workspace.chat(chat_id).ok().flatten()
                .ok_or_else(|| AgentToolError::invalid("the existing chat is unavailable"))?;
            let config = chat.config.as_ref();
            let sandbox = config.map_or(SandboxLevel::WorkspaceWrite, |config| config.sandbox);
            let auto = config.is_some_and(|config| config.auto_approve);
            if args.requested_sandbox.is_some_and(|requested| requested != sandbox)
                || args.requested_auto_approve.is_some_and(|requested| requested != auto)
            {
                return Err(AgentToolError::invalid(
                    "The existing worker's sandbox or Auto mode differs from the request. Pass newChat with a fresh key to start a separate chat.",
                ));
            }
            Ok(())
        };
        if self.workspace.ledger_holds(&operation_key) {
            if self.workspace.ledger_holds(&inputs_key) {
                let selected = selection()?;
                if let Some((chat, _)) = &selected {
                    validate_posture(chat)?;
                }
                return Ok(json!({ "replayed": true, "reuseChatId": selected.as_ref().map(|v| &v.0), "deliveryMode": selected.as_ref().map(|v| &v.1) }));
            }
            // A claim made before the request carried its posture bound the
            // old fingerprint. It is the same request, already accepted, so
            // it replays what it selected; the posture check still guards a
            // reused worker.
            if let Some(legacy) = args.legacy_inputs_hash.as_deref().map(str::trim)
                && self.workspace.ledger_holds(&child_chat_ledger_keys(&operation_id, legacy).1)
            {
                let selected = selection_under(&format!("agent-child-chat:reuse:{operation_id}:{legacy}:"))?;
                if let Some((chat, _)) = &selected {
                    validate_posture(chat)?;
                }
                return Ok(json!({ "replayed": true, "reuseChatId": selected.as_ref().map(|v| &v.0), "deliveryMode": selected.as_ref().map(|v| &v.1) }));
            }
            return Err(WorkOutlineError::new(
                mast_proto::work_outline::WorkOutlineErrorCode::OperationConflict,
                "idempotency_key was already used to create a chat with different inputs; \
                 use a new key for a new chat",
            )
            .into());
        }
        // Inputs first: a crash between the two marks leaves the operation
        // unclaimed, and the retry claims both.
        let selected = match selection()? {
            Some(selected) => {
                validate_posture(&selected.0)?;
                Some(selected)
            },
            None => match (args.reuse_chat_id.as_deref(), args.delivery_mode.as_deref()) {
                (Some(chat_id), Some(mode)) if matches!(mode, "run" | "steer" | "queue" | "awaitingInput") => {
                    if chat_id.contains(':') || chat_id.is_empty() || chat_id.len() > 64 {
                        return Err(AgentToolError::invalid("invalid reuse chat id"));
                    }
                    validate_posture(chat_id)?;
                    let key = format!("{selection_prefix}{chat_id}:{mode}");
                    self.workspace.ledger_mark(&key).map_err(ledger)?;
                    Some((chat_id.to_owned(), mode.to_owned()))
                }
                (None, None) => None,
                _ => return Err(AgentToolError::invalid("invalid reuse selection")),
            },
        };
        self.workspace.ledger_mark(&inputs_key).map_err(ledger)?;
        self.workspace.ledger_mark(&operation_key).map_err(ledger)?;
        Ok(json!({ "replayed": false, "reuseChatId": selected.as_ref().map(|v| &v.0), "deliveryMode": selected.as_ref().map(|v| &v.1) }))
    }

    /// Queue the first Turn of a child Chat created by the MCP `create_chat`
    /// tool. Every id derives from `(token Chat, idempotencyKey)`, so a retry
    /// (or a second call with the same key) never queues a second Turn; the
    /// Chat must be the one that key names and a child of the token's Chat.
    /// The Run request is rebuilt here from the child's stored config (the
    /// caller supplies only the prompt and attachments), so an agent can
    /// never widen the child's sandbox, approval mode, cwd, or harness.
    fn queue_child_chat_turn(
        &self,
        context: &CallContext,
        arguments: &Value,
    ) -> Result<Value, AgentToolError> {
        let operation_id = context.operation_id(arguments)?;
        let args: QueueChildTurnArgs = parse_args(arguments)?;
        let chat_id = derive_id(&operation_id, roles::CHAT);
        if args.chat_id != chat_id {
            return Err(AgentToolError::refused(
                AgentToolErrorCode::Forbidden,
                "chatId is not the Chat this idempotencyKey created",
            ));
        }
        let chat = self
            .workspace
            .chat(&chat_id)
            .ok()
            .flatten()
            .ok_or_else(|| AgentToolError::invalid("the child Chat does not exist yet"))?;
        if chat.parent_chat_id.as_deref() != Some(context.grant.chat_id.as_str()) {
            return Err(AgentToolError::refused(
                AgentToolErrorCode::Forbidden,
                "agents may only start Chats they created",
            ));
        }
        // A first Turn is a message: the Mast Manager's rule applies to it.
        crate::mast_manager_authority::refuse_send(&self.workspace, self.tokens.personal_assistant(), &context.grant.chat_id, &chat_id)
            .map_err(|reason| AgentToolError::refused(AgentToolErrorCode::Forbidden, reason))?;
        if args.prompt.trim().is_empty() {
            return Err(AgentToolError::invalid("prompt is empty"));
        }
        if args.attachments.len() > MAX_CHILD_ATTACHMENTS
            || args
                .attachments
                .iter()
                .any(|path| !std::path::Path::new(path).is_absolute())
        {
            return Err(AgentToolError::invalid(format!(
                "attachments must be at most {MAX_CHILD_ATTACHMENTS} absolute paths"
            )));
        }
        let space = chat
            .space_id
            .as_deref()
            .and_then(|id| self.workspace.space(id).ok().flatten());
        let request = child_run_request(&chat, space.as_ref(), args.prompt, args.attachments);
        let message_id = derive_id(&operation_id, roles::MESSAGE);
        let command_id = derive_id(&operation_id, roles::COMMAND);
        let payload = SessionCommandPayload::Run {
            request,
            message_id: message_id.clone(),
        };
        let doc_host = self.doc_host.as_ref().ok_or_else(|| {
            AgentToolError::refused(AgentToolErrorCode::Unsupported, "no chat host")
        })?;
        let queued = doc_host
            .queue_command_with_id(&chat_id, &command_id, payload)
            .map_err(|e| AgentToolError::invalid(e.to_string()))?;
        Ok(json!({
            "chatId": chat_id,
            "messageId": message_id,
            "commandId": command_id,
            "queued": queued,
        }))
    }
}

impl AgentToolsService {
    /// `work_outline_read_subtree`: the caller's item (or a descendant) with
    /// its descendants, each with its attached Chats and open user action
    /// requests, from ONE snapshot. Read-only; the target must be the
    /// caller's item or inside its subtree.
    fn read_subtree(
        &self,
        context: &CallContext,
        arguments: &Value,
    ) -> Result<Value, AgentToolError> {
        let args: ReadSubtreeArgs = parse_args(arguments)?;
        let target_arg = non_empty(args.work_item_id).map(|id| self.resolve_work_item_id(context, &id)).transpose()?;
        // A Chat with no item reads any item of its Space it names.
        let root = context.read_root(target_arg.as_deref(), "reading a subtree")?;
        let target = target_arg.unwrap_or_else(|| root.clone());
        let max_depth = args
            .max_depth
            .unwrap_or(DEFAULT_SUBTREE_DEPTH)
            .min(MAX_SUBTREE_DEPTH);
        let snapshot = self.work_outline.snapshot(&context.grant.space_id);
        if snapshot.item(&target).is_none()
            || (context.admin_space.is_none() && !in_agent_scope(&snapshot, &root, &target))
        {
            return Err(WorkOutlineError::unauthorized(
                "Agents may only read their own work item, its descendants, and their project",
            )
            .into());
        }
        let sessions = lock(&self.sessions).clone();
        let mut requests: HashMap<&str, Vec<&mast_proto::UserActionRequestView>> = HashMap::new();
        for request in snapshot
            .user_action_requests
            .iter()
            .filter(|r| r.is_unresolved())
        {
            requests
                .entry(request.work_item_id.as_str())
                .or_default()
                .push(request);
        }
        let walk = SubtreeWalk {
            snapshot: &snapshot,
            workspace: &self.workspace,
            sessions: sessions.as_ref(),
            requests: &requests,
            include_archived: args.include_archived,
            include_completed: args.include_completed,
            max_depth,
        };
        let mut count = 0usize;
        let mut truncated = false;
        let tree = walk
            .node(&target, 0, &mut count, &mut truncated)
            .unwrap_or(Value::Null);
        let mut result = json!({
            "chatId": context.grant.chat_id,
            "rootWorkItemId": root,
            "workItemId": target,
            "maxDepth": max_depth,
            "includeArchived": args.include_archived,
            "includeCompleted": args.include_completed,
            "itemCount": count,
            "truncated": truncated,
            "tree": tree,
        });
        if args.include_launch_chat_ids {
            let launch_target = snapshot.item(&target).filter(|item| item.is_project)
                .and_then(|_| snapshot.worker_destination_for(&target))
                .filter(|destination| !snapshot.is_within(destination, &root))
                .unwrap_or(&target);
            result["launchChatIds"] = json!(snapshot.item(launch_target).map(|item| &item.chat_ids));
        }
        Ok(result)
    }

    /// Authenticate and durably prepare an explicit final handback. Wake
    /// delivery is performed separately by the async engine service.
    pub fn prepare_final_handback(
        &self,
        params: &AgentToolCallParams,
    ) -> Result<mast_doc::registry::final_handback::FinalHandbackIntent, AgentToolError> {
        let context = self.call_context(params)?;
        if let Some(item) = context.current_item_id()
            && lock(&self.review_dispatch).as_ref()
                .is_some_and(|dispatch| dispatch.is_reviewer_for(&item, &context.grant.chat_id))
        {
            return Err(WorkOutlineError::unauthorized(
                "A dispatched reviewer cannot hand back the item it reviews. Report your findings without finalHandback.",
            ).into());
        }
        let operation_id = context.operation_id(&params.arguments)?;
        let args: FinalHandbackArgs = parse_args(&params.arguments)?;
        let report = args.report.trim();
        if report.is_empty() || report.len() > mast_proto::MAX_WORKER_REPORT_BYTES {
            return Err(AgentToolError::invalid("report must be nonempty and within the worker report size limit"));
        }
        self.workspace.prepare_final_handback(
            &operation_id, &context.grant.chat_id, &context.grant.space_id,
            &args.expected_generation, report, args.keep_chat,
        ).map_err(AgentToolError::invalid)
    }

    /// Authorize and shape an engine-internal child launch, and keep the call on its chat's in-flight count until it is executed.
    pub fn prepare_child_launch(&self, params: &AgentToolCallParams) -> Result<ChildLaunch, AgentToolError> {
        // Counted from before the call is prepared until its launch ends, with
        // no gap in between: the launch runs in the RPC layer after this returns.
        let call = self.tokens.authenticate(&params.token).ok().map(|grant| self.tokens.begin_call(&grant.chat_id));
        let prepared = self.prepare_child_launch_inner(params)?;
        if let Some(call) = call {
            self.tokens.hold_prepared(&prepared.launch.operation_id, call);
        }
        Ok(prepared)
    }

    /// Authorize and shape an engine-internal child launch.
    fn prepare_child_launch_inner(
        &self,
        params: &AgentToolCallParams,
    ) -> Result<ChildLaunch, AgentToolError> {
        let context = self.call_context(params)?;
        let operation_id = context.operation_id(&params.arguments)?;
        let mut args: LaunchChildArgs = parse_args(&params.arguments)?;
        args.work_item_id = self.resolve_work_item_id(&context, &args.work_item_id)?;
        if args.prompt.trim().is_empty() {
            return Err(AgentToolError::invalid(
                "a prompt is required to start a chat for a work item",
            ));
        }
        let root = match context.current_item_id() {
            Some(item) => item,
            None if context.admin_space.is_some() => args.work_item_id.clone(),
            None => context.require_item("starting a chat for a work item")?,
        };
        let snapshot = self.work_outline.snapshot(&context.grant.space_id);
        if snapshot.item(&args.work_item_id).is_none()
            || (context.admin_space.is_none()
                && !in_agent_scope(&snapshot, &root, &args.work_item_id))
        {
            return Err(WorkOutlineError::unauthorized(
                "Agents may only start chats for their own work item, its descendants, and \
                 their project",
            )
            .into());
        }
        // The project itself stands for its worker destination, except when a
        // Manager starts that project's own Manager.
        if args.standing_role == Some(mast_proto::StandingRoleKind::Manager) {
            self.check_manager_launch(&context, &snapshot, &args.work_item_id)?;
        }
        if args.standing_role != Some(mast_proto::StandingRoleKind::Manager)
            && let Some(item) = snapshot.item(&args.work_item_id)
            && item.is_project
            && let Some(destination) = snapshot.worker_destination_for(&args.work_item_id)
            && !snapshot.is_within(destination, &root)
        {
            args.work_item_id = destination.to_owned();
        }
        let caller = self
            .workspace
            .chat(&context.grant.chat_id)
            .ok()
            .flatten()
            .ok_or_else(AgentToolError::unauthenticated)?;
        let config = match self
            .workspace
            .standing_role_of_chat(&context.grant.chat_id)
            .filter(|role| role.role == mast_proto::StandingRoleKind::Manager)
        {
            Some(_) => manager_worker_config(
                caller.config.as_ref(),
                // A Manager, Lead or verifier child takes its own role's
                // default, not the Worker one.
                child_default_model(&snapshot, &args),
                args.config,
                args.harness_omitted,
                args.model_omitted,
            ),
            None => lead_worker_config(&snapshot, &args, caller.config.as_ref()),
        };
        if let Some(config) = &config {
            let caller_is_lead = self.chat_is_lead(&context.grant.chat_id);
            check_child_config(caller.config.as_ref(), config, caller_is_lead)?;
            if config.auto_approve {
                tracing::info!(
                    parent_chat_id = %context.grant.chat_id,
                    work_item_id = %args.work_item_id,
                    "agent started an Auto child chat"
                );
            }
        }
        let account_id = self.authorized_child_account(
            &context,
            config.as_ref().map(|c| c.harness),
            args.account_id.as_deref(),
        )?;
        // A caller that names a harness or model chose a new worker on purpose;
        // only an unqualified launch continues the item's stopped one.
        if args.standing_role.is_some_and(|role| {
            !matches!(
                role,
                mast_proto::StandingRoleKind::Lead | mast_proto::StandingRoleKind::Coordinator | mast_proto::StandingRoleKind::Manager
            )
        }) {
            return Err(AgentToolError::invalid("a child can only be started as a lead, a coordinator or a manager"));
        }
        // A caller can only narrow a child to a review; any other role is refused.
        if args.launch_role.is_some_and(|role| !matches!(role, mast_proto::LaunchRole::Reviewer | mast_proto::LaunchRole::Verifier))
            || (args.launch_role.is_some() && args.standing_role.is_some())
        {
            return Err(AgentToolError::invalid("a child's launch role can only be reviewer or verifier"));
        }
        let requested_sandbox = config.as_ref().filter(|_| args.sandbox_requested).map(|c| c.sandbox);
        let requested_auto = config.as_ref().filter(|_| args.auto_approve_requested).map(|c| c.auto_approve);
        let continues = if args.separate || args.standing_role.is_some() || args.launch_role.is_some() || !(args.harness_omitted && args.model_omitted) {
            None
        } else {
            self.continuation_source(&context, &snapshot, &args.work_item_id, &operation_id)?
        };
        Ok(ChildLaunch {
            launch: mast_proto::CreateChatForWorkItemParams {
                work_item_id: args.work_item_id,
                initial_prompt: mast_proto::WorkItemPrompt {
                    text: args.prompt,
                    attachments: Vec::new(),
                },
                config,
                execution_override: None,
                worktree_choice: None,
                operation_id,
                parent_chat_id: Some(context.grant.chat_id.clone()),
                target_device_id: None,
                account_id,
                standing_role: args.standing_role,
                launch_role: args.launch_role,
            },
            continues,
            requested_sandbox,
            requested_auto,
            explicit_route: !(args.harness_omitted && args.model_omitted),
        })
    }

    /// A Manager may start the Manager of a project strictly inside its own
    /// project, while that slot is vacant (the launch's slot check also
    /// enforces one live holder). The new Manager keeps the caller as parent.
    fn check_manager_launch(&self, context: &CallContext, snapshot: &mast_proto::WorkOutlineSnapshot, project: &str) -> Result<(), AgentToolError> {
        let held = self.workspace.standing_role_of_chat(&context.grant.chat_id).filter(|role| role.role == mast_proto::StandingRoleKind::Manager);
        let Some(role) = held else {
            return Err(AgentToolError::invalid("only a Manager can start a Manager"));
        };
        if !snapshot.item(project).is_some_and(|item| item.is_project) {
            return Err(AgentToolError::invalid("only a project has a Manager: make the item a project first (work_outline_admin project step)"));
        }
        if role.scope_item_id == project || !snapshot.is_within(&role.scope_item_id, project) {
            return Err(WorkOutlineError::unauthorized("a Manager can only start the Manager of a project strictly inside its own project").into());
        }
        Ok(())
    }

    /// Authorize a Manager's Lead launch on a paired device, counted like a child launch.
    pub fn prepare_peer_lead(&self, params: &AgentToolCallParams) -> Result<PeerLeadLaunch, AgentToolError> {
        // Counted from before the call is prepared until its launch ends, with
        // no gap in between: the launch runs in the RPC layer after this returns.
        let call = self.tokens.authenticate(&params.token).ok().map(|grant| self.tokens.begin_call(&grant.chat_id));
        let prepared = self.prepare_peer_lead_inner(params)?;
        if let Some(call) = call {
            self.tokens.hold_prepared(&prepared.launch.operation_id, call);
        }
        Ok(prepared)
    }

    /// Authorize a Manager's request to start a Lead on a paired device. The
    /// launch is for the caller's own item or a descendant, parented to the
    /// caller; the engine then admits it (see `RpcService::launch_peer_lead`).
    fn prepare_peer_lead_inner(&self, params: &AgentToolCallParams) -> Result<PeerLeadLaunch, AgentToolError> {
        let context = self.call_context(params)?;
        let operation_id = context.operation_id(&params.arguments)?;
        let args: LaunchPeerLeadArgs = parse_args(&params.arguments)?;
        let work_item_id = self.resolve_work_item_id(&context, &args.work_item_id)?;
        let root = match context.current_item_id() {
            Some(item) => item,
            None => context.require_item("starting a Lead on a paired device")?,
        };
        let snapshot = self.work_outline.snapshot(&context.grant.space_id);
        if snapshot.item(&work_item_id).is_none() || !in_agent_scope(&snapshot, &root, &work_item_id) {
            return Err(WorkOutlineError::unauthorized(
                "Agents may only start a Lead for their own work item, its descendants, and their project",
            )
            .into());
        }
        let peer = args.peer.trim().to_owned();
        if peer.is_empty() || args.space_id.trim().is_empty() {
            return Err(AgentToolError::invalid("peer (the paired device) and peerProject (its Space) are required"));
        }
        Ok(PeerLeadLaunch {
            launch: mast_proto::CreateChatForWorkItemParams {
                work_item_id,
                initial_prompt: mast_proto::WorkItemPrompt { text: String::new(), attachments: Vec::new() },
                config: Some(args.config),
                execution_override: None,
                worktree_choice: None,
                operation_id,
                parent_chat_id: Some(context.grant.chat_id.clone()),
                target_device_id: None,
                account_id: None,
                standing_role: Some(mast_proto::StandingRoleKind::Lead),
                launch_role: None,
            },
            peer,
            space_id: args.space_id.trim().to_owned(),
        })
    }

    /// The worker a new launch for `item` continues, if the caller already
    /// has one there. Starting a second chat for the same assignment would
    /// leave two writers on one item and its worktree, so the launch becomes a
    /// hand-off of the existing worker instead, which keeps the assignment,
    /// lineage, worktree, configuration and pending wakes. A separate
    /// reviewer or parallel assignment says so with `separate`. Refused while
    /// that worker is running a turn (reuse it, or pass `separate`), and not
    /// attempted for a worker that finished idle (reuse it) or when the caller
    /// named a harness or model. A retry of
    /// a launch that already handed its worker off finds the source from the
    /// recorded hand-off.
    fn continuation_source(
        &self,
        context: &CallContext,
        snapshot: &mast_proto::WorkOutlineSnapshot,
        item: &str,
        operation_id: &str,
    ) -> Result<Option<String>, AgentToolError> {
        let caller = &context.grant.chat_id;
        let Some(view) = snapshot.item(item) else { return Ok(None) };
        let successor = mast_proto::work_outline::derive_id(operation_id, mast_proto::work_outline::roles::CHAT);
        let mut candidates = Vec::new();
        for id in &view.chat_ids {
            if id == caller || *id == successor {
                continue;
            }
            let Some(chat) = self.workspace.chat(id).ok().flatten() else { continue };
            if chat.parent_chat_id.as_deref() != Some(caller.as_str()) || chat.device_id != self.workspace.device_id() {
                continue;
            }
            if self.workspace.handed_off_to(id).as_deref() == Some(successor.as_str()) {
                return Ok(Some(id.clone()));
            }
            if chat.archived || self.workspace.chat_in_standing_role(id) {
                continue;
            }
            candidates.push(chat);
        }
        let Some(source) = candidates.into_iter().max_by_key(|chat| chat.created_at) else { return Ok(None) };
        // Only a worker whose last turn errored (a usage limit, a crash) is
        // continued. An idle worker that finished is reused by `create_chat`,
        // and a running one is not duplicated.
        let status = lock(&self.sessions).as_ref().and_then(|sessions| sessions.session_status(&source.id))
            .map(|session| session.status);
        match status {
            Some(mast_proto::SessionStatus::Working | mast_proto::SessionStatus::AwaitingInput) => {
                return Err(AgentToolError::invalid(format!(
                    "this item already has a running worker, {}; send it the prompt (create_chat reuses it), or pass newChat to start a separate reviewer or parallel assignment",
                    source.id
                )));
            }
            Some(mast_proto::SessionStatus::Errored) => {}
            Some(mast_proto::SessionStatus::Idle) | None => return Ok(None),
        }
        Ok(Some(source.id))
    }

    /// Authorize a successor launch, counted like a child launch.
    pub fn prepare_orchestrator_successor(&self, params: &AgentToolCallParams) -> Result<OrchestratorSuccessor, AgentToolError> {
        // Counted from before the call is prepared until its launch ends, with
        // no gap in between: the launch runs in the RPC layer after this returns.
        let call = self.tokens.authenticate(&params.token).ok().map(|grant| self.tokens.begin_call(&grant.chat_id));
        let prepared = self.prepare_orchestrator_successor_inner(params)?;
        if let Some(call) = call {
            self.tokens.hold_prepared(&prepared.launch.operation_id, call);
        }
        Ok(prepared)
    }

    /// Authorize a successor launch. By default the caller hands itself off,
    /// with its own item and configuration. With `sourceChat` a coordinator or
    /// Manager hands off one of its own children, or a chat on an item in its
    /// subtree or project, that cannot run a turn (a worker at its usage
    /// limit): the successor takes the source's item, configuration and
    /// permission ceiling, never the caller's.
    fn prepare_orchestrator_successor_inner(
        &self,
        params: &AgentToolCallParams,
    ) -> Result<OrchestratorSuccessor, AgentToolError> {
        let context = self.call_context(params)?;
        let operation_id = context.operation_id(&params.arguments)?;
        let summary = params.arguments.get("summary").and_then(Value::as_str)
            .filter(|s| !s.trim().is_empty())
            .ok_or_else(|| AgentToolError::invalid("summary is required"))?;
        // A Lead a paired Manager started here has no item of this device's
        // outline (its item is the Manager's); it hands off on a local item
        // made for its chat, as a hand-off from the dialog does.
        // A Space Manager has no item: it hands only itself off, down its
        // own path (`hand_off_space_manager`), which the RPC layer picks from
        // `space_manager`.
        let space_manager = self.workspace.chat_was_space_manager(&context.grant.chat_id);
        // A Mast Manager with no Space has no item either: it hands only
        // itself off, down `hand_off_mast_manager`.
        let mast_manager = !space_manager
            && context.current_item_id().is_none()
            && self.workspace.chat(&context.grant.chat_id).ok().flatten().is_some_and(|chat| {
                chat.space_id.as_deref().is_none_or(str::is_empty)
                    && (self.tokens.personal_assistant().designates(&chat.id)
                        || self.tokens.personal_assistant().designates(&mast_proto::work_outline::derive_id(
                            &operation_id,
                            mast_proto::work_outline::roles::CHAT,
                        )))
            });
        let own_item = match context.current_item_id() {
            Some(item) => item,
            None if space_manager || mast_manager => String::new(),
            None if self.workspace.peer_lead_item(&context.grant.chat_id).is_some() => self
                .workspace
                .ensure_chat_work_item(&context.grant.chat_id)
                .map_err(|error| AgentToolError::invalid(error.to_string()))?,
            None => context.require_item("handing off orchestration")?,
        };
        #[derive(serde::Deserialize)]
        struct Selection {
            harness: Option<mast_proto::HarnessId>,
            model: Option<String>,
            reasoning: Option<mast_proto::ReasoningLevel>,
            #[serde(default, rename = "modelOptions")]
            model_options: serde_json::Map<String, Value>,
            #[serde(default, rename = "contextWindow")]
            context_window: Option<Value>,
            #[serde(default, rename = "sourceChat")]
            source_chat: Option<String>,
            #[serde(rename = "autoApprove")]
            auto_approve: Option<bool>,
        }
        let selection: Selection = serde_json::from_value(params.arguments.clone())
            .map_err(|error| AgentToolError::invalid(format!("invalid hand-off selection: {error}")))?;
        // `contextWindow` is shorthand for the `contextWindow` model option,
        // the way the hand-off dialog sends it; an integer is a token count.
        let mut model_options = selection.model_options;
        match selection.context_window {
            None | Some(Value::Null) => {}
            Some(Value::String(window)) if !window.trim().is_empty() => {
                model_options.insert("contextWindow".into(), Value::String(window.trim().to_owned()));
            }
            Some(Value::Number(tokens)) if tokens.as_u64().is_some_and(|t| t > 0) => {
                model_options.insert("contextWindow".into(), Value::String(tokens.to_string()));
            }
            Some(_) => return Err(AgentToolError::invalid("contextWindow must be a non-empty string or a positive token count")),
        }
        let caller_id = context.grant.chat_id.clone();
        if space_manager {
            if selection.source_chat.as_deref().is_some_and(|s| !s.trim().is_empty()) {
                return Err(AgentToolError::invalid("a Space Manager hands off only itself; omit sourceChat"));
            }
            if selection.auto_approve == Some(true) {
                return Err(AgentToolError::refused(
                    AgentToolErrorCode::Forbidden,
                    "autoApprove refused: a Space Manager runs read-only and on Ask",
                ));
            }
        }
        if mast_manager && selection.source_chat.as_deref().is_some_and(|s| !s.trim().is_empty()) {
            return Err(AgentToolError::invalid("a Mast Manager with no Space hands off only itself; omit sourceChat"));
        }
        let (source, work_item_id) = match selection.source_chat.as_deref().map(str::trim).filter(|s| !s.is_empty()) {
            Some(requested) => self.delegated_hand_off_source(&context, &own_item, requested, &operation_id)?,
            None => (caller_id.clone(), own_item),
        };
        let source_row = self.workspace.chat(&source).ok().flatten()
            .ok_or_else(AgentToolError::unauthenticated)?;
        // A standing role archives its chat when it rotates; a retry of that
        // hand-off must reach the launch, which replays or refuses it.
        // A chat a hand-off archived may repeat that hand-off's own operation.
        let replay = mast_proto::work_outline::derive_id(&operation_id, mast_proto::work_outline::roles::CHAT);
        if source == caller_id
            && source_row.archived
            && !source_row.is_standing_role_predecessor()
            && !self.workspace.hand_off_recorded(&source, &replay)
        {
            return Err(AgentToolError::invalid("an archived chat cannot hand off orchestration"));
        }
        let launch_role = crate::model_defaults::hand_off_successor_role(&self.workspace, &source_row, &operation_id);
        let mut config = source_row.config;
        if selection.auto_approve == Some(true) {
            if source == caller_id {
                check_child_auto_approve(config.as_ref(), true)?;
            } else {
                check_child_auto_approve(self.workspace.chat_config(&caller_id).as_ref(), true)?;
                // A delegated hand-off must also respect the source's ceiling.
                if !config.as_ref().is_some_and(|config| config.auto_approve) {
                    return Err(AgentToolError::refused(
                        AgentToolErrorCode::Forbidden,
                        "autoApprove refused: sourceChat must also be on Auto",
                    ));
                }
            }
        }
        if let (Some(config), Some(auto_approve)) = (config.as_mut(), selection.auto_approve) {
            config.auto_approve = auto_approve;
        }
        Ok(OrchestratorSuccessor {
            launch: mast_proto::CreateChatForWorkItemParams {
                work_item_id,
                initial_prompt: mast_proto::WorkItemPrompt { text: summary.to_owned(), attachments: Vec::new() },
                config,
                execution_override: None,
                worktree_choice: None,
                operation_id,
                parent_chat_id: None,
                target_device_id: None,
                account_id: None,
                standing_role: None,
                launch_role,
            },
            delegated: source != caller_id,
            space_manager,
            mast_manager,
            source,
            harness: selection.harness,
            model: selection.model,
            reasoning: selection.reasoning,
            model_options,
        })
    }

    /// Authorize a `swap_worker` call: a current Manager or Lead moving one of
    /// its workers, a chat it created or one on an item in its item's subtree
    /// or project. The swap itself (checkpoint, successor) is the engine's.
    pub(crate) fn prepare_worker_swap(&self, params: &AgentToolCallParams) -> Result<WorkerSwap, AgentToolError> {
        let context = self.call_context(params)?;
        let snapshot = self.work_outline.snapshot(&context.grant.space_id);
        let role = self.workspace.standing_role_of_chat(&context.grant.chat_id)
            .filter(|role| matches!(role.role, mast_proto::StandingRoleKind::Manager | mast_proto::StandingRoleKind::Lead | mast_proto::StandingRoleKind::Coordinator))
            .filter(|role| snapshot.item(&role.scope_item_id).is_some_and(|item| item.archived_at.is_none()))
            .ok_or_else(|| AgentToolError::refused(
                AgentToolErrorCode::Forbidden, "swap_worker requires a current Manager or Lead role"))?;
        context.operation_id(&params.arguments)?;
        #[derive(serde::Deserialize)]
        #[serde(rename_all = "camelCase")]
        struct Args {
            chat: String,
            harness: Option<mast_proto::HarnessId>,
            model: Option<String>,
            account_id: Option<String>,
            when: Option<String>,
            reason: Option<String>,
        }
        let args: Args = parse_args(&params.arguments)?;
        let clean = |what: &str, value: Option<String>| -> Result<Option<String>, AgentToolError> {
            let Some(value) = value.map(|v| v.trim().to_owned()).filter(|v| !v.is_empty()) else { return Ok(None) };
            if value.len() > 128 || value.contains(':') || value.chars().any(char::is_control) {
                return Err(AgentToolError::invalid(format!("{what} must be a plain id of at most 128 characters")));
            }
            Ok(Some(value))
        };
        let (model, account) = (clean("model", args.model)?, clean("accountId", args.account_id)?);
        let now = match args.when.as_deref().map(str::trim).filter(|w| !w.is_empty()) {
            None | Some("after_turn") => false,
            Some("now") => true,
            Some(other) => return Err(AgentToolError::invalid(format!("when must be after_turn or now, not {other}"))),
        };
        let reason: String = args.reason.unwrap_or_default().chars().filter(|c| !c.is_control()).take(200).collect();
        let chats = self.workspace.read_chats().map_err(|e| AgentToolError::invalid(e.to_string()))?;
        let worker = resolve_id(&args.chat, chats.iter().map(|chat| chat.id.as_str()), "chat")?;
        let caller = &context.grant.chat_id;
        if worker == *caller {
            return Err(AgentToolError::invalid("a chat cannot swap itself; hand off with hand_off_orchestrator"));
        }
        let row = chats.iter().find(|chat| chat.id == worker).ok_or_else(AgentToolError::unauthenticated)?;
        let own_item = context.current_item_id().unwrap_or_else(|| role.scope_item_id.clone());
        let item = self.workspace.chat_assigned_work_item(&worker, &context.grant.space_id);
        let created = row.parent_chat_id.as_deref() == Some(caller.as_str());
        let scoped = item.as_deref().is_some_and(|item| in_agent_scope(&snapshot, &own_item, item));
        if row.space_id.as_deref() != Some(context.grant.space_id.as_str()) || !(created || scoped) {
            return Err(WorkOutlineError::unauthorized(
                "chat must be a worker you created or one on an item in your own item's subtree or project",
            ).into());
        }
        if row.device_id != self.workspace.device_id() {
            return Err(AgentToolError::invalid("the worker runs on another device; swap it from that device"));
        }
        let current = self.workspace.chat_config(&worker).map(|config| config.harness)
            .ok_or_else(|| AgentToolError::invalid("the worker has no configuration"))?;
        let harness = args.harness.unwrap_or(current);
        if harness == mast_proto::HarnessId::Mock {
            return Err(AgentToolError::invalid("harness is not available"));
        }
        if account.is_some() && !crate::managed_accounts::supports_managed_accounts(harness) {
            return Err(AgentToolError::invalid("accountId needs a harness with managed accounts"));
        }
        Ok(WorkerSwap { worker, harness: args.harness, model, account, reason, now })
    }

    /// The chat `sourceChat` names and its work item, when the caller may hand
    /// it off: a chat the caller created, or one on an item in the caller's
    /// subtree or project. Never the caller itself, a standing-role chat (a
    /// Manager or assistant rotates through its own role) or a chat on another
    /// device. A retry after the source was archived by the hand-off still
    /// resolves it.
    fn delegated_hand_off_source(
        &self, context: &CallContext, own_item: &str, requested: &str, operation_id: &str,
    ) -> Result<(String, String), AgentToolError> {
        let chats = self.workspace.read_chats().map_err(|e| AgentToolError::invalid(e.to_string()))?;
        let source = resolve_id(requested, chats.iter().map(|chat| chat.id.as_str()), "chat")?;
        let caller = &context.grant.chat_id;
        if source == *caller {
            return Err(AgentToolError::invalid("sourceChat is your own chat; omit it to hand yourself off"));
        }
        let row = chats.iter().find(|chat| chat.id == source).ok_or_else(AgentToolError::unauthenticated)?;
        let item = self.workspace.chat_assigned_work_item(&source, &context.grant.space_id);
        let created = row.parent_chat_id.as_deref() == Some(caller.as_str());
        let snapshot = self.work_outline.snapshot(&context.grant.space_id);
        let scoped = item.as_deref().is_some_and(|item| in_agent_scope(&snapshot, own_item, item));
        if row.space_id.as_deref() != Some(context.grant.space_id.as_str()) || !(created || scoped) {
            return Err(WorkOutlineError::unauthorized(
                "sourceChat must be a chat you created or one on an item in your own item's subtree or project",
            ).into());
        }
        if row.device_id != self.workspace.device_id() {
            return Err(AgentToolError::invalid("sourceChat runs on another device; hand it off from that device"));
        }
        if self.workspace.chat_in_standing_role(&source) {
            return Err(AgentToolError::invalid("a Manager or assistant chat hands off through its own role, not through sourceChat"));
        }
        if row.archived {
            let successor = mast_proto::work_outline::derive_id(operation_id, mast_proto::work_outline::roles::CHAT);
            if !self.workspace.hand_off_recorded(&source, &successor) {
                return Err(AgentToolError::invalid("sourceChat is archived; nothing to hand off"));
            }
        }
        let item = item.ok_or_else(|| AgentToolError::invalid("sourceChat has no work item"))?;
        Ok((source, item))
    }
}

/// An authorized Lead launch on a paired device.
pub struct PeerLeadLaunch {
    pub launch: mast_proto::CreateChatForWorkItemParams,
    pub peer: String,
    pub space_id: String,
}

/// An authorized child launch for a work item.
pub struct ChildLaunch {
    pub launch: mast_proto::CreateChatForWorkItemParams,
    /// The caller's existing worker on the item that this launch continues as
    /// a hand-off, unless the caller asked for a separate assignment.
    pub continues: Option<String>,
    pub requested_sandbox: Option<SandboxLevel>,
    pub requested_auto: Option<bool>,
    /// The caller named the harness or the model: balanced failover keeps the
    /// launch there while that provider is under its soft cap.
    pub explicit_route: bool,
}

/// An authorized `hand_off_orchestrator` launch.
pub struct OrchestratorSuccessor {
    pub launch: mast_proto::CreateChatForWorkItemParams,
    /// The chat handed off: the caller, or with `sourceChat` one of its chats.
    pub source: String,
    /// Whether the caller handed off a chat other than itself.
    pub delegated: bool,
    /// The caller is (or was) a Space Manager: it has no item, and its
    /// successor is made by `hand_off_space_manager`.
    pub space_manager: bool,
    /// The caller is the Mast Manager with no Space: its successor is made
    /// by `hand_off_mast_manager`.
    pub mast_manager: bool,
    pub harness: Option<mast_proto::HarnessId>,
    pub model: Option<String>,
    pub reasoning: Option<mast_proto::ReasoningLevel>,
    pub model_options: serde_json::Map<String, Value>,
}

/// An authorized `swap_worker` call.
pub(crate) struct WorkerSwap {
    pub worker: String,
    pub harness: Option<mast_proto::HarnessId>,
    pub model: Option<String>,
    pub account: Option<String>,
    pub reason: String,
    /// Interrupt a running turn instead of waiting for it to end.
    pub now: bool,
}

/// One `work_outline_read_subtree` walk.
struct SubtreeWalk<'a> {
    snapshot: &'a mast_proto::WorkOutlineSnapshot,
    workspace: &'a WorkspaceHost,
    sessions: Option<&'a SessionsEngine>,
    requests: &'a HashMap<&'a str, Vec<&'a mast_proto::UserActionRequestView>>,
    include_archived: bool,
    include_completed: bool,
    max_depth: u32,
}

impl SubtreeWalk<'_> {
    /// Keep completed ancestors when their visible subtree contains work needing attention.
    fn has_attention(&self, item: &mast_proto::WorkItemView) -> bool {
        if self.requests.contains_key(item.id.as_str()) {
            return true;
        }
        if item.chat_ids.iter().any(|id| {
            self.workspace.chat(id).ok().flatten().is_some_and(|chat| {
                !chat.archived && self.sessions.and_then(|s| s.session_status(id)).is_some_and(|session| {
                    matches!(session.status, mast_proto::SessionStatus::Working | mast_proto::SessionStatus::AwaitingInput)
                })
            })
        }) {
            return true;
        }
        item.child_ids.iter().filter_map(|id| self.snapshot.item(id))
            .filter(|child| self.include_archived || child.archived_at.is_none())
            .any(|child| self.has_attention(child))
    }

    /// The nested node for `id` (depth 0 = the read's root), depth-first in
    /// outline order; `None` once [`MAX_SUBTREE_ITEMS`] is reached (which
    /// also sets `truncated`).
    fn node(&self, id: &str, depth: u32, count: &mut usize, truncated: &mut bool) -> Option<Value> {
        let item = self.snapshot.item(id)?;
        if *count >= MAX_SUBTREE_ITEMS {
            *truncated = true;
            return None;
        }
        *count += 1;
        let mut completed_omitted = 0usize;
        let visible_children: Vec<&str> = item
            .child_ids
            .iter()
            .filter_map(|child| self.snapshot.item(child))
            .filter(|child| self.include_archived || child.archived_at.is_none())
            .filter(|child| {
                let omit = !self.include_completed
                    && child.effective_status == mast_proto::WorkItemEffectiveStatus::Completed
                    && !self.has_attention(child);
                completed_omitted += usize::from(omit);
                !omit
            })
            .map(|child| child.id.as_str())
            .collect();
        let mut children = Vec::new();
        let mut omitted = 0usize;
        if depth < self.max_depth {
            for child in &visible_children {
                match self.node(child, depth + 1, count, truncated) {
                    Some(node) => children.push(node),
                    None => omitted += 1,
                }
            }
        } else {
            omitted = visible_children.len();
        }
        let chats = self.chats_of(item);
        let open = self.requests.get(id).map(Vec::as_slice).unwrap_or_default();
        let mut node = json!({
            "id": item.id,
            "title": item.title,
            "status": item.status,
            "effectiveStatus": item.effective_status,
            "waitingUntil": item.waiting_until,
            "waitingReason": item.waiting_reason,
            "chats": chats.0,
            "openUserActionRequests": open
                .iter()
                .take(MAX_SUBTREE_ITEM_ROWS)
                .map(|r| json!({
                    "id": r.id,
                    "links": r.links,
                    "facts": r.facts,
                    "options": r.options,
                    "text": r.text,
                    "detail": r.info.as_deref().map(|d| d.chars().take(MAX_SUBTREE_DETAIL_CHARS).collect::<String>()),
                    "detailTruncated": r.info.as_deref().is_some_and(|d| d.chars().count() > MAX_SUBTREE_DETAIL_CHARS),
                    "originChatId": r.chat_id,
                    "createdAt": r.created_at,
                }))
                .collect::<Vec<_>>(),
            "children": children,
            "completedOmitted": completed_omitted,
        });
        if item.archived_at.is_some() {
            node["archived"] = json!(true);
        }
        if chats.1 > 0 {
            node["chatsOmitted"] = json!(chats.1);
        }
        if open.len() > MAX_SUBTREE_ITEM_ROWS {
            node["openUserActionRequestsOmitted"] = json!(open.len() - MAX_SUBTREE_ITEM_ROWS);
        }
        if omitted > 0 {
            node["childrenOmitted"] = json!(omitted);
        }
        Some(node)
    }

    /// The item's attached Chats (id, title, status, lastMessageAt) and how
    /// many were left out. Superseded scheduled runs are not listed.
    fn chats_of(&self, item: &mast_proto::WorkItemView) -> (Vec<Value>, usize) {
        let mut chats = Vec::new();
        let mut omitted = 0usize;
        for chat_id in self.snapshot.listed_chat_ids(item) {
            let Some(chat) = self.workspace.chat(chat_id).ok().flatten() else {
                continue;
            };
            if chat.archived && !self.include_archived {
                continue;
            }
            // A Manager's first start is hidden until its message is queued.
            if chat.standing_role_provisional().is_some() {
                continue;
            }
            if chats.len() >= MAX_SUBTREE_ITEM_ROWS {
                omitted += 1;
                continue;
            }
            let session = self.sessions.and_then(|s| s.session_status(chat_id));
            let status = match &session {
                Some(session) => match session.status {
                    mast_proto::SessionStatus::Working => "working",
                    mast_proto::SessionStatus::AwaitingInput => "awaitingInput",
                    mast_proto::SessionStatus::Errored => "errored",
                    mast_proto::SessionStatus::Idle => "idle",
                },
                None => "idle",
            };
            let mut value = json!({
                "id": chat.id,
                "url": mast_proto::session_link::session_link(&chat.id),
                "title": chat.title,
                "status": status,
                "awaitingInput": session.as_ref().and_then(|s| s.awaiting_input.as_ref()),
                "lastTurnToolFailures": session.as_ref().and_then(|s| s.last_turn_tool_failures.as_ref()),
                "lastMessageAt": chat.last_message_at,
            });
            if chat.archived {
                value["archived"] = json!(true);
            }
            chats.push(value);
        }
        (chats, omitted)
    }
}

/// The first Run of a child Chat, from the child's stored config and row
/// only: what a composer send in that Chat would queue (its harness, model,
/// sandbox, approval mode, and cwd; the host overwrites the cwd of an
/// execution-bound Chat and resolves instructions at dispatch).
fn child_run_request(
    chat: &mast_proto::Chat,
    space: Option<&mast_proto::Space>,
    prompt: String,
    attachments: Vec<String>,
) -> RunRequest {
    let config = chat.config.as_ref();
    RunRequest {
        origin: Default::default(),
        scheduled_task: None, scheduled_notion_writes: None, approval_rules: config.is_some_and(|c| c.approval_rules),
        prompt,
        harness: config.map(|c| c.harness),
        model: config.and_then(|c| c.model.clone()),
        reasoning: config.and_then(|c| c.reasoning),
        model_options: config.map(|c| c.model_options.clone()).unwrap_or_default(),
        cwd: chat
            .cwd
            .clone()
            .or_else(|| space.map(|s| s.path.clone()))
            .unwrap_or_else(|| "~".into()),
        sandbox: config
            .map(|c| c.sandbox)
            .unwrap_or(SandboxLevel::WorkspaceWrite),
        auto_approve: config.is_some_and(|c| c.auto_approve),
        resume: None,
        fork_from: None,
        attachments,
        worktree: None,
        instructions: None,
    }
}

/// The approval card id a build reply may carry: a job cancelled while its card was being
/// raised has had the card superseded, so there is nothing left to answer.
fn live_build_approval(state: crate::build_jobs::JobState, approval: Option<String>) -> Option<String> {
    if state == crate::build_jobs::JobState::Cancelled { None } else { approval }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn mast_links_and_other_users_homes() {
        for url in ["mast://chat/c-1", "mast://open/chat/c-1?workspace=w", "mast-artifact:abc123"] {
            assert!(is_mast_link(url), "{url}");
        }
        for url in ["mast://chat/", "mast-artifact:", "mast://open/chat/a b", "mast://other/x"] {
            assert!(!is_mast_link(url), "{url}");
        }
        let home = std::path::Path::new("/home/me");
        assert!(not_another_users_home(std::path::Path::new("/tmp/x.log"), home));
        assert!(not_another_users_home(std::path::Path::new("/home/me/.skills/a.md"), home));
        assert!(!not_another_users_home(std::path::Path::new("/home/other/a.md"), home));
        assert!(not_another_users_home(std::path::Path::new("/home/other"), std::path::Path::new("/root")));
        let temp_home = std::path::Path::new("/tmp/run/home");
        assert!(not_another_users_home(std::path::Path::new("/tmp/run/build.log"), temp_home));
    }

    #[test]
    fn work_past_its_deadline_is_given_up_on_and_work_within_it_returns() {
        let quick = run_with_deadline("quick", std::time::Duration::from_secs(5), || 7);
        assert_eq!(quick, Some(7));
        let started = std::time::Instant::now();
        let stuck = run_with_deadline("stuck", std::time::Duration::from_millis(100), || {
            std::thread::sleep(std::time::Duration::from_secs(3));
            7
        });
        assert_eq!(stuck, None);
        assert!(started.elapsed() < std::time::Duration::from_secs(2), "the caller does not wait for the stuck work");
    }

    #[test]
    fn a_build_cancelled_before_its_card_was_raised_replies_without_an_approval_id() {
        use crate::build_jobs::JobState;
        let id = || Some("card-1".to_owned());
        assert_eq!(live_build_approval(JobState::Cancelled, id()), None);
        assert_eq!(live_build_approval(JobState::AwaitingApproval, id()), id());
        assert_eq!(live_build_approval(JobState::Queued, id()), id());
    }

    #[test]
    fn catalog_worker_requires_explicit_report_and_leaf_task_role() {
        use mast_proto::{AgentRoleProfile, TaskClass, TaskRole, WorkItemTaskSpec};

        assert_eq!(assigned_catalog_role(None), None);
        let mut spec = WorkItemTaskSpec::default();
        assert_eq!(assigned_catalog_role(Some(&spec)), None);
        spec.required_report = true;
        for (role, expected) in [
            (TaskRole::Implementer, Some(AgentRoleProfile::Worker)),
            (TaskRole::TestAuthor, Some(AgentRoleProfile::Worker)),
            (TaskRole::DocWriter, Some(AgentRoleProfile::Worker)),
            (TaskRole::Reviewer, Some(AgentRoleProfile::Verifier)),
            (TaskRole::SpecAuditor, Some(AgentRoleProfile::Verifier)),
            (TaskRole::LeadIntegrator, None),
            (TaskRole::ArchitectPlanner, None),
        ] {
            spec.task_class = TaskClass { role, ..Default::default() };
            assert_eq!(assigned_catalog_role(Some(&spec)), expected);
        }
    }

    #[test]
    fn child_catalog_role_respects_review_roles_and_worker_fallback() {
        use mast_proto::AgentRoleProfile::{Verifier, Worker};
        use mast_proto::{TaskRole, WorkItemTaskSpec};

        let spec = |role| WorkItemTaskSpec {
            required_report: true,
            task_class: mast_proto::TaskClass { role, ..Default::default() },
            ..Default::default()
        };
        let worker = spec(TaskRole::Implementer);
        let reviewer = spec(TaskRole::Reviewer);
        let coordinator = spec(TaskRole::LeadIntegrator);
        let optional = WorkItemTaskSpec { required_report: false, ..worker.clone() };
        for (stored, spec, expected) in [
            (Some("reviewer"), None, Some(Verifier)),
            (Some("verifier"), None, Some(Verifier)),
            (Some("reviewer"), Some(&worker), Some(Verifier)),
            (Some("worker"), Some(&reviewer), Some(Verifier)),
            (None, Some(&reviewer), Some(Verifier)),
            (None, Some(&worker), Some(Worker)),
            (None, None, None),
            (Some("worker"), Some(&worker), Some(Worker)),
            (Some("worker"), None, Some(Worker)),
            (Some("worker"), Some(&coordinator), None),
            (Some("worker"), Some(&optional), None),
            (Some("unknown"), None, None),
            (Some("coordinator"), None, None),
            (Some("coordinator"), Some(&worker), Some(Worker)),
        ] {
            assert_eq!(narrowed_catalog_role(stored, spec), expected, "stored {stored:?}, spec {spec:?}");
        }
    }

    #[test]
    fn work_outline_linear_issue_urls_and_identifiers_parse() {
        for value in ["ENG-123", "https://linear.app/issue/ENG-123", "https://linear.app/acme/issue/ENG-123/title"] {
            assert_eq!(parse_linear_issue(value).unwrap().external_id, "ENG-123");
        }
        assert!(parse_linear_issue("https://example.com/issue/ENG-123").is_err());
    }

    #[test]
    fn identifiers_require_unique_prefixes() {
        let ids = ["abcdef111", "abcdef222", "123456789"];
        assert_eq!(resolve_id("123456", ids.into_iter(), "request").unwrap(), "123456789");
        let error = resolve_id("abcdef", ids.into_iter(), "request").unwrap_err().to_wire_message();
        assert!(error.contains("ambiguous: matches abcdef111, abcdef222"), "{error}");
        assert!(resolve_id("abcde", ids.into_iter(), "request").is_err());
    }

    fn arc() -> Arc<AgentTokens> {
        AgentTokens::new()
    }

    #[test]
    fn tokens_are_random_bound_and_revoked_with_their_lease() {
        let tokens = arc();
        let lease = tokens.mint("chat-1", "run-1", "space-1", "dev-1");
        let other = tokens.mint("chat-1", "run-2", "space-1", "dev-1");
        assert_ne!(lease.token(), other.token());
        assert!(lease.token().len() >= 64);
        let grant = tokens.authenticate(lease.token()).unwrap();
        assert_eq!(
            (
                grant.chat_id.as_str(),
                grant.run_id.as_str(),
                grant.space_id.as_str()
            ),
            ("chat-1", "run-1", "space-1")
        );
        let token = lease.token().to_owned();
        drop(lease);
        assert_eq!(
            tokens.authenticate(&token).unwrap_err().code(),
            "unauthenticated"
        );
        assert!(tokens.authenticate(other.token()).is_ok());
        assert_eq!(tokens.live_count(), 1);
        drop(other);
        assert_eq!(tokens.live_count(), 0);
    }

    #[test]
    fn forged_absent_and_expired_tokens_are_rejected() {
        let tokens = arc();
        let lease = tokens.mint("chat-1", "run-1", "space-1", "dev-1");
        for forged in ["", "   ", "zat_00000000", &format!("{}x", lease.token())] {
            let err = tokens.authenticate(forged).unwrap_err();
            assert_eq!(err.code(), "unauthenticated", "{forged:?}");
            assert!(
                err.to_wire_message()
                    .starts_with("agent-tools/unauthenticated: ")
            );
        }
        let short =
            tokens.mint_with_ttl("chat-1", "run-2", "space-1", "dev-1", Some(Duration::ZERO));
        assert!(tokens.authenticate(short.token()).is_err());
        let long = tokens.mint_with_ttl(
            "chat-1",
            "run-3",
            "space-1",
            "dev-1",
            Some(Duration::from_secs(3600)),
        );
        assert!(tokens.authenticate(long.token()).is_ok());
    }

    #[test]
    fn a_lease_outliving_its_registry_is_harmless() {
        let tokens = arc();
        let lease = tokens.mint("c", "r", "s", "d");
        drop(tokens);
        drop(lease);
    }

    #[test]
    fn injection_carries_the_token_in_env_only() {
        let launch = AgentToolsLaunch {
            command: PathBuf::from("/bin/mast"),
            args: vec!["mcp".into()],
            ipc_port: Some(27655),
        };
        let injection = launch.injection("zat_secret").unwrap();
        assert_eq!(injection.server_name, "mast-agent");
        assert_eq!(injection.args, vec!["mcp".to_owned()]);
        assert_eq!(injection.env.len(), 2);
        assert_eq!(injection.env["MAST_AGENT_TOKEN"], "zat_secret");
        assert_eq!(injection.env["MAST_IPC_PORT"], "27655");
        assert!(!injection.env.contains_key("ZERON_AGENT_TOKEN"));
        assert!(!injection.env.contains_key("ZERON_IPC_PORT"));
        // LEGACY_SERVER_NAME remains recognized for rendering older saved transcripts.
        assert!(mast_proto::agent_tools::is_server_name("zeron-agent"));
        assert!(mast_proto::agent_tools::is_server_name("mast-agent"));
        assert!(!mast_proto::agent_tools::is_server_name("zeron"));
        assert!(!injection.args.iter().any(|a| a.contains("zat_secret")));
        assert!(!injection.command.to_string_lossy().contains("zat_secret"));
    }

    #[test]
    fn default_launch_dials_the_bound_port_or_injects_nothing() {
        let launch = AgentToolsLaunch {
            command: PathBuf::from("/bin/zeron"),
            args: vec!["mcp".into()],
            ipc_port: None,
        };
        // Process-global: this is the only unit test that touches it.
        note_bound_ipc_port(0);
        assert!(
            launch.injection("zat_x").is_none(),
            "no bound port, no tools"
        );
        note_bound_ipc_port(41234);
        assert_eq!(
            launch.injection("zat_x").unwrap().env["MAST_IPC_PORT"],
            "41234"
        );
        note_bound_ipc_port(0);
    }

    fn worker_config(model: Option<&str>) -> mast_proto::ChatConfig {
        mast_proto::ChatConfig {
            harness: mast_proto::HarnessId::ClaudeCode,
            model: model.map(str::to_owned),
            reasoning: None,
            model_options: Default::default(),
            sandbox: SandboxLevel::WorkspaceWrite,
            auto_approve: false,
            approval_rules: false,
        }
    }

    #[test]
    fn a_leads_workers_can_write_but_never_beyond_the_lead_which_is_bounded_by_the_manager() {
        let manager = worker_config(Some("claude-opus-5-5"));
        let mut lead = manager.clone();
        lead.sandbox = SandboxLevel::WorkspaceWrite;
        let mut worker = lead.clone();
        check_child_config(Some(&manager), &lead, false).unwrap();
        check_child_config(Some(&lead), &worker, true).unwrap();
        worker.sandbox = SandboxLevel::DangerFullAccess;
        assert!(check_child_config(Some(&lead), &worker, true).is_err(), "no wider than the Lead");
        let mut wide_lead = manager.clone();
        wide_lead.sandbox = SandboxLevel::DangerFullAccess;
        assert!(check_child_config(Some(&manager), &wide_lead, false).is_err(), "a Lead is no wider than the Manager");
        // A Lead stored with full access (under a full-access Manager) keeps that reach for its workers.
        assert!(check_child_config(Some(&wide_lead), &worker, true).is_ok(), "a full-access Lead's worker");
    }

    #[test]
    fn a_reviewer_is_narrowed_to_its_parents_cap_with_auto_resolved() {
        let with = |sandbox, auto_approve| mast_proto::ChatConfig { sandbox, auto_approve, ..worker_config(None) };
        let narrowed = |child: &mast_proto::ChatConfig, parent: Option<&mast_proto::ChatConfig>, lead| {
            let out = narrow_check_role_config(mast_proto::StandingRoleKind::Reviewer, child, parent, lead);
            check_child_config(parent, &out, lead).expect("a narrowed Reviewer passes the child check");
            (out.sandbox, out.auto_approve)
        };
        let (ro, ww, full) = (SandboxLevel::ReadOnly, SandboxLevel::WorkspaceWrite, SandboxLevel::DangerFullAccess);
        // Auto would run full access: it is dropped and the sandbox capped at workspace-write.
        assert_eq!(narrowed(&with(ww, true), Some(&with(full, true)), false), (ww, false));
        assert_eq!(narrowed(&with(full, false), None, false), (ww, false));
        // A read-only parent that is not a Lead keeps its Reviewer read-only.
        assert_eq!(narrowed(&with(ww, true), Some(&with(ro, false)), false), (ro, false));
        // A read-only Lead's cap is workspace-write.
        assert_eq!(narrowed(&with(ww, true), Some(&with(ro, false)), true), (ww, false));
        // A read-only request is never widened, and read-only on Auto stays read-only.
        assert_eq!(narrowed(&with(ro, false), Some(&with(full, false)), false), (ro, false));
        assert_eq!(narrowed(&with(ro, true), None, false), (ro, false));
    }

    /// A Verifier has no fixed ceiling (it builds) but is never wider than
    /// its parent allows a child, and keeps Auto only under an Auto parent.
    #[test]
    fn a_verifier_is_narrowed_to_its_parents_cap_keeping_auto_only_under_an_auto_parent() {
        let with = |sandbox, auto_approve| mast_proto::ChatConfig { sandbox, auto_approve, ..worker_config(None) };
        let narrowed = |child: &mast_proto::ChatConfig, parent: Option<&mast_proto::ChatConfig>, lead| {
            let out = narrow_check_role_config(mast_proto::StandingRoleKind::Verifier, child, parent, lead);
            check_child_config(parent, &out, lead).expect("a narrowed Verifier passes the child check");
            (out.sandbox, out.auto_approve)
        };
        let (ro, ww, full) = (SandboxLevel::ReadOnly, SandboxLevel::WorkspaceWrite, SandboxLevel::DangerFullAccess);
        // Full access asked: read-only under a read-only parent, workspace-write under a workspace-write one.
        assert_eq!(narrowed(&with(full, false), Some(&with(ro, false)), false), (ro, false));
        assert_eq!(narrowed(&with(full, false), Some(&with(ww, false)), false), (ww, false));
        // No workspace-write ceiling: full access under a full-access parent.
        assert_eq!(narrowed(&with(full, false), Some(&with(full, false)), false), (full, false));
        // Auto is kept under an Auto parent; under any other it is dropped,
        // leaving no more than the sandbox asked for.
        assert_eq!(narrowed(&with(ww, true), Some(&with(ww, true)), false), (ww, true));
        assert_eq!(narrowed(&with(ww, true), Some(&with(full, false)), false), (ww, false));
        assert_eq!(narrowed(&with(ww, true), Some(&with(ww, false)), false), (ww, false));
        // A read-only Auto Lead caps at workspace-write, which Auto would exceed.
        assert_eq!(narrowed(&with(ww, true), Some(&with(ro, true)), true), (ww, false));
        // No parent caps at workspace-write; a read-only request is never widened.
        assert_eq!(narrowed(&with(full, true), None, false), (ww, false));
        assert_eq!(narrowed(&with(ro, false), Some(&with(full, true)), false), (ro, false));
    }

    #[test]
    fn a_manager_workers_default_to_sonnet_and_stay_within_the_managers_cap() {
        let mut caller = worker_config(Some("claude-opus-5-5"));
        caller.sandbox = SandboxLevel::ReadOnly;
        let config = manager_worker_config(Some(&caller), None, None, true, true).unwrap();
        assert_eq!(config.harness, mast_proto::HarnessId::ClaudeCode);
        assert_eq!(config.model.as_deref(), Some("claude-sonnet-5-5"));
        assert!(!config.auto_approve);
        check_child_config(Some(&caller), &config, false).unwrap();
    }

    #[test]
    fn a_manager_worker_without_a_config_inherits_the_managers_auto_mode() {
        let mut caller = worker_config(Some("claude-opus-5-5"));
        caller.auto_approve = true;
        let config = manager_worker_config(Some(&caller), None, None, true, true).unwrap();
        assert!(config.auto_approve);
        check_child_config(Some(&caller), &config, false).unwrap();
        caller.auto_approve = false;
        let config = manager_worker_config(Some(&caller), None, None, true, true).unwrap();
        assert!(!config.auto_approve);
    }

    #[test]
    fn a_manager_workers_take_the_projects_worker_model_but_keep_an_explicit_one() {
        let role = Some(mast_proto::StandingRoleModel {
            harness: "claude-code".into(),
            model: Some("claude-haiku-5-5".into()),
        });
        let filled = manager_worker_config(None, role.clone(), Some(worker_config(None)), false, false).unwrap();
        assert_eq!(filled.model.as_deref(), Some("claude-haiku-5-5"));
        let explicit =
            manager_worker_config(None, role, Some(worker_config(Some("claude-opus-5-5"))), false, false).unwrap();
        assert_eq!(explicit.model.as_deref(), Some("claude-opus-5-5"));
    }

    #[test]
    fn a_public_create_chat_that_omits_the_model_gets_the_worker_default_but_an_explicit_one_wins() {
        // The MCP layer fills in the Mast default model whatever the caller said.
        let role: Option<mast_proto::StandingRoleModel> = None;
        let filled = worker_config(Some("claude-opus-5-5"));
        let omitted = manager_worker_config(None, role.clone(), Some(filled.clone()), true, true).unwrap();
        assert_eq!(omitted.model.as_deref(), Some("claude-sonnet-5-5"));
        let explicit = manager_worker_config(None, role.clone(), Some(filled.clone()), true, false).unwrap();
        assert_eq!(explicit.model.as_deref(), Some("claude-opus-5-5"));
        // A named harness other than the default keeps its filled-in model.
        let mut other = filled;
        other.harness = mast_proto::HarnessId::Codex;
        other.model = Some("gpt-codex".into());
        let kept = manager_worker_config(None, role, Some(other), false, true).unwrap();
        assert_eq!(kept.harness, mast_proto::HarnessId::Codex);
        assert_eq!(kept.model.as_deref(), Some("gpt-codex"));
    }

    #[test]
    fn minted_tokens_expire_absolutely_unless_renewed() {
        let tokens = arc();
        let lease = tokens.mint("c", "r", "s", "d");
        let grant = tokens.authenticate(lease.token()).unwrap();
        assert_eq!(grant.ttl, Some(DEFAULT_TOKEN_TTL));
        let at = grant.expires_at.expect("an absolute expiry");
        assert!(at > Instant::now() + DEFAULT_TOKEN_TTL - Duration::from_secs(60));

        // Renewal pushes a live token's expiry out by its TTL.
        let short = tokens.mint_with_ttl("c", "r2", "s", "d", Some(Duration::from_millis(200)));
        std::thread::sleep(Duration::from_millis(120));
        short.renew();
        std::thread::sleep(Duration::from_millis(120));
        assert!(
            tokens.authenticate(short.token()).is_ok(),
            "renewed in time"
        );
        // A driver that stops renewing loses the token though it holds the lease.
        std::thread::sleep(Duration::from_millis(250));
        assert!(tokens.authenticate(short.token()).is_err());
        short.renew();
        assert!(tokens.authenticate(short.token()).is_err(), "never revived");
    }

    fn cfg(sandbox: SandboxLevel, auto: bool) -> mast_proto::ChatConfig {
        serde_json::from_value(json!({
            "harness": "codex", "model": "m", "sandbox": sandbox, "autoApprove": auto,
        }))
        .unwrap()
    }

    #[test]
    fn auto_children_need_an_auto_parent() {
        use SandboxLevel::*;
        let auto_parent = cfg(WorkspaceWrite, true);
        assert!(check_child_config(Some(&auto_parent), &cfg(WorkspaceWrite, true), false).is_ok());
        assert!(check_child_config(Some(&auto_parent), &cfg(DangerFullAccess, true), false).is_ok());
        // An Ask parent is refused, even with a full-access sandbox.
        for parent in [cfg(WorkspaceWrite, false), cfg(DangerFullAccess, false)] {
            let err = check_child_config(Some(&parent), &cfg(WorkspaceWrite, true), false).unwrap_err();
            assert!(
                format!("{err:?}").contains("autoApprove refused"),
                "{err:?}"
            );
        }
        assert!(check_child_config(None, &cfg(WorkspaceWrite, true), false).is_err());
        // Omitted (Ask) stays allowed under either parent.
        assert!(check_child_config(Some(&auto_parent), &cfg(WorkspaceWrite, false), false).is_ok());
        let ask = cfg(WorkspaceWrite, false);
        assert!(check_child_config(Some(&ask), &cfg(WorkspaceWrite, false), false).is_ok());
        assert!(check_child_config(Some(&ask), &cfg(DangerFullAccess, false), false).is_err());
        // Read-only children stay read-only and never count as full access.
        assert_eq!(effective_rank(ReadOnly, true), sandbox_rank(ReadOnly));
        let ro_auto = cfg(ReadOnly, true);
        assert!(check_child_config(Some(&ro_auto), &cfg(ReadOnly, true), false).is_ok());
        assert!(check_child_config(Some(&ro_auto), &cfg(WorkspaceWrite, true), false).is_err());
    }

    #[test]
    fn a_lead_may_start_workspace_write_children_on_every_harness_and_no_other_read_only_parent_may() {
        use SandboxLevel::*;
        // A Lead runs read-only; its workers do not.
        let lead = cfg(ReadOnly, false);
        for harness in ["claude-code", "codex", "antigravity"] {
            let child: mast_proto::ChatConfig = serde_json::from_value(json!({
                "harness": harness, "model": "m", "sandbox": "workspace-write", "autoApprove": false,
            })).unwrap();
            assert!(check_child_config(Some(&lead), &child, true).is_ok(), "{harness} under a Lead");
            // Any other read-only parent is still refused.
            let err = check_child_config(Some(&lead), &child, false).unwrap_err();
            assert!(format!("{err:?}").contains("wider sandbox"), "{harness}: {err:?}");
        }
        // The exemption stops at workspace-write, and Auto still needs an Auto parent.
        assert!(check_child_config(Some(&lead), &cfg(DangerFullAccess, false), true).is_err());
        assert!(check_child_config(Some(&lead), &cfg(WorkspaceWrite, true), true).is_err());
        assert!(check_child_config(Some(&lead), &cfg(ReadOnly, false), true).is_ok());
    }

    #[test]
    fn an_auto_lead_still_caps_its_children_at_workspace_write() {
        use SandboxLevel::*;
        // An Auto Lead is read-only with Auto on: its own Auto must not lift the cap to full access.
        let auto_lead = cfg(ReadOnly, true);
        assert!(check_child_config(Some(&auto_lead), &cfg(WorkspaceWrite, false), true).is_ok());
        assert!(check_child_config(Some(&auto_lead), &cfg(ReadOnly, false), true).is_ok());
        let err = check_child_config(Some(&auto_lead), &cfg(DangerFullAccess, false), true).unwrap_err();
        assert!(format!("{err:?}").contains("wider sandbox"), "{err:?}");
        // An Auto child runs full access unless it is read-only, so it is refused too; a read-only Auto child is not wider.
        assert!(check_child_config(Some(&auto_lead), &cfg(WorkspaceWrite, true), true).is_err());
        assert!(check_child_config(Some(&auto_lead), &cfg(DangerFullAccess, true), true).is_err());
        assert!(check_child_config(Some(&auto_lead), &cfg(ReadOnly, true), true).is_ok());
        // A non-Lead Auto parent keeps its Auto reach.
        assert!(check_child_config(Some(&cfg(WorkspaceWrite, true)), &cfg(DangerFullAccess, true), false).is_ok());
        // A Lead that is not on Auto cannot start an Auto child at all.
        assert!(check_child_config(Some(&cfg(ReadOnly, false)), &cfg(ReadOnly, true), true).is_err());
    }

    #[test]
    fn child_runs_take_only_prompt_and_attachments_from_the_caller() {
        let chat: mast_proto::Chat = serde_json::from_value(json!({
            "id": "child", "deviceId": "dev", "archived": false,
            "createdAt": "2026-01-01T00:00:00Z",
            "config": { "harness": "codex", "model": "m-1", "sandbox": "read-only",
                        "autoApprove": false },
        }))
        .unwrap();
        let space: mast_proto::Space = serde_json::from_value(json!({
            "id": "s", "deviceId": "dev", "path": "/repo", "createdAt": "2026-01-01T00:00:00Z",
        }))
        .unwrap();
        let request =
            child_run_request(&chat, Some(&space), "go".into(), vec!["/tmp/a.png".into()]);
        assert_eq!(request.prompt, "go");
        assert_eq!(request.attachments, vec!["/tmp/a.png".to_owned()]);
        assert_eq!(request.harness, Some(mast_proto::HarnessId::Codex));
        assert_eq!(request.model.as_deref(), Some("m-1"));
        assert_eq!(request.sandbox, SandboxLevel::ReadOnly);
        assert!(!request.auto_approve);
        assert_eq!(request.cwd, "/repo");
        assert!(request.worktree.is_none() && request.instructions.is_none());
    }
}
