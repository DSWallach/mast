//! Codex harness: spawns the installed `codex` CLI as `codex app-server` and
//! speaks JSON-RPC 2.0 over stdio — the same interface the Codex IDE extension
//! uses. Resurrected from the pre-ACP driver and modernized.
//!
//! VERSION PIN: the app-server API is EXPERIMENTAL (`capabilities.
//! experimentalApi`); this driver was validated against codex-cli 0.153.4 and
//! re-checked against 0.154.0 (schema via `app-server generate-json-schema
//! --experimental`, plus a live headless probe of the approval surface).
//! Revalidate the method/notification surface when bumping past it.
//!
//! 0.154.0 surface differences hit (all additive/tolerated):
//! - `item/fileChange/requestApproval` carries only `itemId` (+ nullable
//!   `reason`/`grantRoot`) — NO `changes`; the paths are on the preceding
//!   `item/started` fileChange item (tracked per item id for the prompt).
//! - `item/commandExecution/requestApproval` adds `availableDecisions`
//!   (live: `["accept", {acceptWithExecpolicyAmendment}, "cancel"]` — it does
//!   NOT list `decline`, yet `decline` is accepted and ends the item as
//!   `declined` while the turn continues), `proposedExecpolicyAmendment`,
//!   `reason`, `commandActions`, `environmentId`, `startedAtMs`.
//! - `serverRequest/resolved` and `thread/status/changed`
//!   (`activeFlags: ["waitingOnApproval"]`) notifications accompany approvals
//!   (ignored). `turn/interrupt` while an approval is pending ends the turn
//!   `interrupted` without any reply to the request.
//! - imageGeneration follows the 0.154.0 schema (savedPath only).
//! - The user's `model = "gpt-5.5"` default 404s on this machine; nothing to
//!   do with the harness (zeron always sends an explicit model).
//!
//! - `initialize` handshake (clientInfo + `capabilities.experimentalApi`) then
//!   the `initialized` notification; unknown notification methods tolerated.
//! - `thread/start` (or `thread/resume` with a fresh-start fallback) →
//!   `SessionStarted`; `turn/start` carries the prompt, model, effort,
//!   `sandboxPolicy`, and approval policy.
//! - Notifications map to [`AgentEvent`]s: agentMessage/reasoning deltas (both
//!   `delta`/`textDelta` spellings), item lifecycles → typed ToolCall/ToolResult,
//!   `thread/tokenUsage/updated` → Usage, turn/completed|failed|aborted → Done.
//! - Approvals + sandbox follow `RunRequest::auto_approve`:
//!   - `true` (yolo): approval policy `"never"` + sandbox forced to
//!     `danger-full-access` — parity with the Claude adapter's
//!     bypass-permissions mode; the wire never surfaces approvals.
//!   - `false`: approval policy `"on-request"` + the request's own sandbox
//!     (zeron sends `workspace-write`, network on). Sandbox escalations arrive
//!     as server requests — `item/commandExecution/requestApproval`,
//!     `item/fileChange/requestApproval`, `item/permissions/requestApproval` —
//!     and round-trip through [`RunControls::request_input`] as a synthesized
//!     Yes/No question (the engine's input bridge owns the
//!     `InputRequested`/`InputResolved` lifecycle). Yes → `accept` (permissions:
//!     the requested profile, scope `turn`), No → `decline` (deny, turn
//!     continues), answer channel dropped → `cancel` (deny + abort the turn).
//!     There is no wall-clock timeout, like every other input-bridge question;
//!     the main loop never blocks on a pending approval, so steering and
//!     interrupt still work, and pending prompts are dropped with the session.
//!     Legacy v1 approval methods stay
//!     unsupported (JSON-RPC error = denied).
//!   - Title runs are always read-only + `"never"`.
//! - Subagents are full child app-server threads. Parent spawn items establish
//!   their stable ownership; content arriving before the spawn is buffered.
//!   A registered child's notifications route through an EXPLICIT table
//!   ([`normalize::route_child_notification`]) — content, errors and child turns
//!   become tagged [`AgentEvent::Subagent`] events; unrelated child bookkeeping is
//!   consumed so it can never settle the parent turn, and unknown methods
//!   fall through to the parent path (fail open, never silent loss).
//! - Steering: `turn/steer { expectedTurnId }` into the live turn; a rejected
//!   steer (the turn-completed race) is queued and delivered as the next
//!   `turn/start` on the same thread. The session is persistent across turns
//!   while the steering mailbox lives.
//! - Interrupt: cancelling [`RunControls::interrupt`] sends `turn/interrupt`,
//!   escalating to SIGTERM → SIGKILL if the child is unresponsive; the stream
//!   always ends with `Done { status: Interrupted }`.

pub(crate) mod catalog;
mod context;
mod context_profile;
pub mod instructions;
mod normalize;
mod usage;
mod subagents;

use std::collections::{HashMap, HashSet, VecDeque};
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use futures::StreamExt;
use futures::stream::BoxStream;
use serde_json::{Value, json};
use tokio::io::AsyncBufReadExt;
use tokio::sync::mpsc;

use mast_proto::{
    AgentEvent, DoneStatus, HarnessId, Model, ModelOption, ModelOptionChoice, ReasoningLevel,
    RunRequest, SlashCommand, UserInputAnswer, UserInputQuestion,
};

use crate::jsonrpc::{Incoming, RpcClient};
use crate::process::{Command, GroupChild as Child, Stdio};
use crate::{CancellationToken, Harness, HarnessError, RunControls};
use catalog::{
    REASONING_LEVELS, git_writable_roots, sandbox_mode, sandbox_policy_value, static_models,
    to_effort,
};
use normalize::{
    ChildRoute, Phase, ReasoningStream, delta_text, item_id, item_type, notification_thread_id,
    route_child_notification, turn_error_message, turn_id, usage_event,
};

/// Locate the device's installed Codex CLI: `CODEX_EXECUTABLE`, then our own
/// PATH, then the login-shell PATH snapshot (the user's shell init shapes
/// PATH in ways a GUI/service launch never sees — see [`crate::shell_env`]),
/// then known install locations as a last resort. Resolved per call — cheap
/// after the snapshot is cached.
pub fn resolve_codex_executable() -> Option<PathBuf> {
    if let Some(p) = std::env::var_os("CODEX_EXECUTABLE").filter(|p| !p.is_empty()) {
        return crate::executable::validate_native_override(&PathBuf::from(p)).ok();
    }
    let mut extra = Vec::new();
    if let Some(home) = crate::executable::home_dir() {
        extra.push(home.join(".local").join("bin").join("codex"));
        extra.push(home.join(".codex").join("bin").join("codex"));
        extra.push(home.join(".npm-global").join("bin").join("codex"));
    }
    extra.push(PathBuf::from("/opt/homebrew/bin/codex"));
    extra.push(PathBuf::from("/usr/local/bin/codex"));
    crate::executable::find_on_paths("codex", extra)
}

/// A ready-to-spawn `codex login` command for the engine's account flow.
///
/// Shares the harness's full resolution (`CODEX_EXECUTABLE`, PATH, login-shell
/// snapshot, and install locations) and
/// its child-PATH composition, so "Add account" launches exactly the binary
/// the harness itself would run. `CODEX_HOME` isolates the login from the live
/// `~/.codex` session; the caller owns stdio wiring and cancellation.
pub fn login_command(codex_home: &std::path::Path) -> Result<Command, HarnessError> {
    let exe = CodexHarness::new().resolve_executable()?;
    let mut cmd = Command::new(&exe);
    crate::compose_child_path(&mut cmd, &exe);
    cmd.arg("login").env("CODEX_HOME", codex_home);
    Ok(cmd)
}

/// The Codex harness. Construct with [`CodexHarness::new`]; tests point it at a
/// fake app server with [`CodexHarness::with_executable`].
pub struct CodexHarness {
    models_cache: crate::catalog::Catalog,
    executable: Option<PathBuf>,
    /// Mast-owned cwd for automatic catalog probes. Never a user project or HOME.
    model_discovery_cwd: Option<PathBuf>,
    /// Grace between `turn/interrupt` and SIGTERM.
    interrupt_grace: Duration,
    /// Grace between SIGTERM and SIGKILL.
    kill_grace: Duration,
    /// `codex --version` instruction probe, cached per executable identity.
    instruction_probe: crate::instruction_support::ProbeCache,
    /// Managed account home (`CODEX_HOME`); `None` = the Default login.
    account_home: Option<PathBuf>,
}

impl Default for CodexHarness {
    fn default() -> Self {
        Self {
            models_cache: crate::catalog::Catalog::default(),
            executable: None,
            model_discovery_cwd: None,
            interrupt_grace: Duration::from_secs(2),
            kill_grace: Duration::from_secs(3),
            instruction_probe: Default::default(),
            account_home: None,
        }
    }
}

impl CodexHarness {
    pub fn new() -> Self {
        Self::default()
    }

    /// Use a fixed CLI binary instead of PATH/known-location resolution.
    pub fn with_executable(mut self, path: impl Into<PathBuf>) -> Self {
        self.executable = Some(path.into());
        self
    }

    /// Run every spawn against this managed account home.
    pub fn with_account_home(mut self, home: impl Into<PathBuf>) -> Self {
        self.account_home = Some(home.into());
        self
    }

    /// Point a spawn at this harness's account home (no-op for Default).
    fn apply_home(&self, cmd: &mut Command) {
        crate::account_home::apply(cmd, HarnessId::Codex, self.account_home.as_deref());
    }

    /// Run automatic model probes in this Mast-owned directory.
    pub fn with_model_discovery_cwd(mut self, path: impl Into<PathBuf>) -> Self {
        self.model_discovery_cwd = Some(path.into());
        self
    }

    /// Tune the interrupt→SIGTERM→SIGKILL escalation timing.
    pub fn with_graces(mut self, interrupt_grace: Duration, kill_grace: Duration) -> Self {
        self.interrupt_grace = interrupt_grace;
        self.kill_grace = kill_grace;
        self
    }

    /// Resolve the executable using the same overrides and search as a run.
    pub fn resolve_executable(&self) -> Result<PathBuf, HarnessError> {
        if let Some(p) = &self.executable {
            return crate::executable::validate_native_override(p);
        }
        if let Some(p) = std::env::var_os("CODEX_EXECUTABLE")
            && !p.is_empty()
        {
            return crate::executable::validate_native_override(&PathBuf::from(p));
        }
        resolve_codex_executable().ok_or_else(|| {
            HarnessError::NotInstalled(
                "codex (searched PATH, the login shell's PATH, ~/.local/bin, \
                 ~/.codex/bin, ~/.npm-global/bin, /opt/homebrew/bin, /usr/local/bin, \
                 and fnm/nvm/volta/pnpm/bun install dirs; set CODEX_EXECUTABLE \
                 to override)"
                    .into(),
            )
        })
    }

    /// Short-lived discovery probe: a `codex app-server` handshake followed by
    /// `skills/list` — the only invocable-listing method the 0.146.x wire has
    /// (custom `~/.codex/prompts` are NOT exposed; the TUI-only built-ins
    /// aren't either). Skills are what the codex TUI itself surfaces as
    /// slash-invocables, listed per-cwd and deduped by name here.
    async fn discover_commands(&self) -> Result<Vec<SlashCommand>, HarnessError> {
        let exe = self.resolve_executable()?;
        let mut cmd = Command::new(&exe);
        cmd.arg("app-server");
        crate::compose_child_path(&mut cmd, &exe);
        self.apply_home(&mut cmd);
        cmd.stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .kill_on_drop(true);
        let mut child = crate::process::spawn(&mut cmd).map_err(|e| {
            if e.kind() == std::io::ErrorKind::NotFound {
                HarnessError::NotInstalled(crate::executable::binary_hint(&exe))
            } else {
                HarnessError::Io(e)
            }
        })?;
        let (Some(stdin), Some(stdout)) = (child.stdin.take(), child.stdout.take()) else {
            shutdown_child(&mut child, self.kill_grace).await;
            return Err(HarnessError::Protocol("codex child has no stdio".into()));
        };
        // The receiver must stay alive for the client's reader loop; agent →
        // client traffic during the probe is ignored.
        let (client, _incoming) = RpcClient::new(stdin, stdout);
        let discovery = async {
            client
                .request(
                    "initialize",
                    json!({
                        "clientInfo": {
                            "name": "mast-native",
                            "title": "Mast",
                            "version": env!("CARGO_PKG_VERSION"),
                        },
                        "capabilities": { "experimentalApi": true },
                    }),
                )
                .await?;
            client.notify("initialized", None);
            let skills = client.request("skills/list", json!({})).await?;
            Ok::<Vec<SlashCommand>, HarnessError>(parse_skill_commands(&skills))
        };
        let result = tokio::time::timeout(Duration::from_secs(10), discovery).await;
        shutdown_child(&mut child, self.kill_grace).await;
        match result {
            Ok(inner) => inner,
            Err(_) => Err(HarnessError::Protocol("command discovery timed out".into())),
        }
    }

    /// Short-lived live catalog probe. `model/list` is paginated and already
    /// applies the signed-in account's rollout/visibility policy, so hidden or
    /// unavailable models (including staged Astra rollouts) never leak into a
    /// successful picker response.
    async fn discover_models(&self) -> Result<Vec<Model>, HarnessError> {
        let exe = self.resolve_executable()?;
        let discovery_cwd =
            crate::executable::model_discovery_cwd(self.model_discovery_cwd.as_deref())?;
        let mut cmd = Command::new(&exe);
        cmd.arg("app-server");
        crate::compose_child_path(&mut cmd, &exe);
        self.apply_home(&mut cmd);
        cmd.current_dir(discovery_cwd);
        cmd.stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .kill_on_drop(true);
        let mut child = crate::process::spawn(&mut cmd).map_err(|e| {
            if e.kind() == std::io::ErrorKind::NotFound {
                HarnessError::NotInstalled(crate::executable::binary_hint(&exe))
            } else {
                HarnessError::Io(e)
            }
        })?;
        let (Some(stdin), Some(stdout)) = (child.stdin.take(), child.stdout.take()) else {
            shutdown_child(&mut child, self.kill_grace).await;
            return Err(HarnessError::Protocol("codex child has no stdio".into()));
        };
        let (client, _incoming) = RpcClient::new(stdin, stdout);
        let discovery = async {
            client
                .request(
                    "initialize",
                    json!({
                        "clientInfo": {
                            "name": "mast-native",
                            "title": "Mast",
                            "version": env!("CARGO_PKG_VERSION"),
                        },
                        "capabilities": { "experimentalApi": true },
                    }),
                )
                .await?;
            client.notify("initialized", None);

            let mut models = Vec::new();
            let mut model_ids = HashSet::new();
            let mut seen_cursors = HashSet::new();
            let mut cursor: Option<String> = None;
            let mut default_model_id: Option<String> = None;
            loop {
                let mut params = json!({ "limit": 20, "includeHidden": false });
                if let Some(cursor) = cursor.as_deref() {
                    params["cursor"] = Value::String(cursor.to_owned());
                }
                let page = client.request("model/list", params).await?;
                if legacy_model_page(&page) {
                    tracing::warn!(binary_path = %exe.display(), binary_version = ?crate::executable::binary_version(&exe), "Model discovery response lacks hidden flags; CLI may be outdated");
                }
                let (page_models, next_cursor) = parse_model_list_page(&page);
                for (model, is_default) in page_models {
                    if model_ids.insert(model.id.clone()) {
                        if is_default && default_model_id.is_none() {
                            default_model_id = Some(model.id.clone());
                        }
                        models.push(model);
                    }
                }
                let Some(next) = next_cursor.filter(|next| !next.is_empty()) else {
                    break;
                };
                if !seen_cursors.insert(next.clone()) {
                    break;
                }
                cursor = Some(next);
            }

            if let Some(default_id) = default_model_id
                && let Some(index) = models.iter().position(|model| model.id == default_id)
                && index != 0
            {
                let default_model = models.remove(index);
                models.insert(0, default_model);
            }
            if models.is_empty() {
                return Err(crate::CatalogFailure {
                    code: crate::CatalogFailureCode::Failed,
                    message: "Codex returned an empty model catalog".into(),
                }
                .into());
            }
            context::enrich(&mut models, self.account_home.as_deref());
            Ok::<Vec<Model>, HarnessError>(models)
        };
        let result = tokio::time::timeout(Duration::from_secs(10), discovery).await;
        shutdown_child(&mut child, self.kill_grace).await;
        match result {
            Ok(inner) => inner,
            Err(_) => Err(HarnessError::Protocol("model discovery timed out".into())),
        }
    }
}

fn reasoning_level(value: &str) -> Option<ReasoningLevel> {
    Some(match value {
        "minimal" => ReasoningLevel::Minimal,
        "low" => ReasoningLevel::Low,
        "medium" => ReasoningLevel::Medium,
        "high" => ReasoningLevel::High,
        "xhigh" => ReasoningLevel::XHigh,
        "max" => ReasoningLevel::Max,
        "ultra" => ReasoningLevel::Ultra,
        "ultracode" => ReasoningLevel::Ultracode,
        "ultrathink" => ReasoningLevel::Ultrathink,
        _ => return None,
    })
}

/// Codex accepts both names, but Mast has historically persisted `fast`.
/// Normalize the app server's `priority` id so live and fallback catalogs do
/// not produce two different settings for the same tier.
fn normalized_service_tier(value: &str) -> &str {
    match value {
        "priority" => "fast",
        other => other,
    }
}

fn service_tier_label(value: &str) -> String {
    match value {
        "fast" | "priority" => "Fast".into(),
        "flex" => "Flex".into(),
        "ultrafast" => "Ultra Fast".into(),
        other => other.to_owned(),
    }
}

fn model_service_tier(item: &Value) -> Option<ModelOption> {
    let mut choices = vec![ModelOptionChoice {
        id: "default".into(),
        label: "Standard".into(),
    }];
    let mut seen = HashSet::from(["default".to_owned()]);
    for tier in item
        .get("serviceTiers")
        .and_then(Value::as_array)
        .map(Vec::as_slice)
        .unwrap_or_default()
    {
        let Some(wire_id) = tier.get("id").and_then(Value::as_str) else {
            continue;
        };
        let id = normalized_service_tier(wire_id).to_owned();
        if !seen.insert(id.clone()) {
            continue;
        }
        let label = tier
            .get("name")
            .and_then(Value::as_str)
            .filter(|name| !name.is_empty())
            .map(str::to_owned)
            .unwrap_or_else(|| service_tier_label(wire_id));
        choices.push(ModelOptionChoice { id, label });
    }
    for tier in item
        .get("additionalSpeedTiers")
        .and_then(Value::as_array)
        .map(Vec::as_slice)
        .unwrap_or_default()
    {
        let Some(wire_id) = tier.as_str() else {
            continue;
        };
        let id = normalized_service_tier(wire_id).to_owned();
        if seen.insert(id.clone()) {
            choices.push(ModelOptionChoice {
                id,
                label: service_tier_label(wire_id),
            });
        }
    }
    if choices.len() == 1 {
        return None;
    }
    let default_choice = item
        .get("defaultServiceTier")
        .and_then(Value::as_str)
        .map(normalized_service_tier)
        .filter(|id| seen.contains(*id))
        .unwrap_or("default")
        .to_owned();
    Some(ModelOption {
        id: "serviceTier".into(),
        label: "Service Tier".into(),
        choices,
        default_choice,
    })
}

fn legacy_model_page(page: &Value) -> bool {
    page.get("data")
        .and_then(Value::as_array)
        .is_some_and(|items| {
            !items.is_empty() && items.iter().all(|item| item.get("hidden").is_none())
        })
}

/// Parse one `model/list` page. Unknown future reasoning levels are ignored
/// independently instead of invalidating the complete catalog.
fn parse_model_list_page(result: &Value) -> (Vec<(Model, bool)>, Option<String>) {
    let mut models = Vec::new();
    for item in result
        .get("data")
        .and_then(Value::as_array)
        .map(Vec::as_slice)
        .unwrap_or_default()
    {
        if item.get("hidden").and_then(Value::as_bool) == Some(true) {
            continue;
        }
        let Some(id) = item
            .get("model")
            .and_then(Value::as_str)
            .or_else(|| item.get("id").and_then(Value::as_str))
            .map(str::trim)
            .filter(|id| !id.is_empty())
        else {
            continue;
        };
        let label = item
            .get("displayName")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|label| !label.is_empty())
            .unwrap_or(id)
            .to_owned();
        let description = item
            .get("description")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|description| !description.is_empty())
            .map(str::to_owned);
        let description = match item
            .get("upgrade")
            .and_then(Value::as_str)
            .filter(|id| !id.is_empty())
        {
            Some(upgrade) => Some(format!(
                "{}(upgrade: {upgrade})",
                description.map(|d| format!("{d} ")).unwrap_or_default()
            )),
            None => description,
        };
        let reasoning_levels = item
            .get("supportedReasoningEfforts")
            .and_then(Value::as_array)
            .into_iter()
            .flatten()
            .filter_map(|effort| {
                effort
                    .get("reasoningEffort")
                    .and_then(Value::as_str)
                    .or_else(|| effort.as_str())
                    .and_then(reasoning_level)
            })
            .collect();
        let options = model_service_tier(item).into_iter().collect();
        models.push((
            Model {
                id: id.to_owned(),
                label,
                description,
                reasoning_levels,
                options,
            },
            item.get("isDefault").and_then(Value::as_bool) == Some(true),
        ));
    }
    let next_cursor = result
        .get("nextCursor")
        .and_then(Value::as_str)
        .map(str::to_owned);
    (models, next_cursor)
}

/// `skills/list` result → picker commands. `data` groups skills by cwd; the
/// same skill appears under every root, so dedupe by name keeping first
/// appearance order. The interface's shortDescription is picker-sized; the
/// top-level description is a model-facing paragraph, kept only as fallback.
fn parse_skill_commands(result: &Value) -> Vec<SlashCommand> {
    let mut seen = std::collections::HashSet::new();
    let mut commands = Vec::new();
    for group in result
        .get("data")
        .and_then(Value::as_array)
        .map(|a| a.as_slice())
        .unwrap_or_default()
    {
        for skill in group
            .get("skills")
            .and_then(Value::as_array)
            .map(|a| a.as_slice())
            .unwrap_or_default()
        {
            let Some(name) = skill
                .get("name")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|n| !n.is_empty())
            else {
                continue;
            };
            if !seen.insert(name.to_owned()) {
                continue;
            }
            let interface = skill.get("interface");
            let description = interface
                .and_then(|i| i.get("shortDescription"))
                .and_then(Value::as_str)
                .filter(|d| !d.is_empty())
                .or_else(|| skill.get("description").and_then(Value::as_str))
                .unwrap_or_default();
            commands.push(SlashCommand {
                name: name.to_owned(),
                description: description.to_owned(),
                input_hint: None,
            });
        }
    }
    commands
}

#[async_trait]
impl Harness for CodexHarness {
    fn id(&self) -> HarnessId {
        HarnessId::Codex
    }
    fn display_name(&self) -> &str {
        // "Codex" (not "Codex CLI") — comet composer/defaults.ts
        // HARNESS_LABEL; must also match the registry's lazy descriptor so
        // the catalog entry doesn't change after the first resolve.
        "Codex"
    }
    fn capabilities(&self) -> crate::HarnessCapabilities {
        crate::capabilities(self.id())
    }
    fn reasoning_levels(&self) -> &[ReasoningLevel] {
        REASONING_LEVELS
    }
    fn installed(&self) -> bool {
        self.resolve_executable().is_ok()
    }

    /// The signed-in account's visible `model/list` is authoritative. A
    /// curated snapshot keeps the picker operational when the experimental
    /// discovery call is unavailable and no last-good catalog exists. Explicit
    /// picker refreshes bypass cooldowns while overlapping callers coalesce.
    fn model_context(&self) -> Result<Option<crate::ModelContext>, HarnessError> {
        crate::model_context::context_in(
            self.id(),
            &self.resolve_executable()?,
            &[],
            self.account_home.as_deref(),
        )
        .map(|mut context| {
            // Retire persisted catalogs written before context choices existed.
            use sha2::Digest as _;
            context.hash = format!("{:x}", sha2::Sha256::digest(format!("codex-context-v1:{}", context.hash)));
            Some(context)
        })
    }
    fn scoped_to_account_home(&self, home: &std::path::Path) -> Option<Arc<dyn Harness>> {
        Some(Arc::new(Self {
            executable: self.executable.clone(),
            model_discovery_cwd: self.model_discovery_cwd.clone(),
            interrupt_grace: self.interrupt_grace,
            kill_grace: self.kill_grace,
            account_home: Some(home.to_path_buf()),
            ..Self::default()
        }))
    }
    fn fallback_models(&self) -> Vec<Model> {
        let mut models = static_models();
        context::enrich(&mut models, self.account_home.as_deref());
        models
    }
    async fn model_catalog(&self, force: bool) -> Result<crate::ModelCatalog, HarnessError> {
        self.model_context()?.unwrap().log();
        self.models_cache
            .get_with(
                force,
                || self.model_context().map(|c| c.unwrap().key()),
                || self.discover_models(),
            )
            .await
    }
    async fn models(&self) -> Result<Vec<Model>, HarnessError> {
        self.resolve_executable()?;
        match self.model_catalog(false).await {
            Ok(catalog) => Ok(catalog.models),
            Err(error) if !crate::CatalogFailure::classify(&error).allows_stale() => Err(error),
            Err(error) => {
                tracing::warn!(%error, source = "static", "Model discovery failed");
                Ok(self.fallback_models())
            }
        }
    }

    /// Skills from a short-lived `skills/list` probe (see
    /// [`Self::discover_commands`]). The composer owns the five-minute cache;
    /// discovery must stay fresh so newly installed user skills appear after
    /// that cache expires without restarting Mast.
    // codex's `skills/list` probe boots without a chat cwd (see
    // `discover_commands`'s own doc comment) — that's this harness's own
    // existing, deliberate simplification, unchanged here.
    async fn commands(&self, _cwd: &str) -> Result<Vec<SlashCommand>, HarnessError> {
        self.discover_commands().await
    }

    /// `Supported` on verified CLI versions (`codex --version`, cached per
    /// executable identity); revision changes need a fresh thread.
    fn instruction_support(&self) -> crate::InstructionSupport {
        match self.resolve_executable() {
            Ok(exe) => self.instruction_probe.get(&exe, instructions::probe),
            Err(err) => crate::InstructionSupport::Unsupported {
                reason: err.to_string(),
                upgrade_hint: Some("Install Codex".into()),
            },
        }
    }

    async fn run(
        &self,
        request: RunRequest,
        controls: RunControls,
    ) -> Result<BoxStream<'static, Result<AgentEvent, HarnessError>>, HarnessError> {
        if request.instructions.is_some() {
            crate::require_instruction_support(self.id(), &self.instruction_support(), &request)?;
            instructions::check_transition(&request)?;
        }
        let agent = self.agent_instructions(&request).await?;
        self.run_with_mode(request, controls, false, None, agent)
            .await
    }

    async fn run_with_agent_tools(
        &self,
        request: RunRequest,
        controls: RunControls,
        tools: crate::AgentToolsInjection,
    ) -> Result<BoxStream<'static, Result<AgentEvent, HarnessError>>, HarnessError> {
        if request.instructions.is_some() {
            crate::require_instruction_support(self.id(), &self.instruction_support(), &request)?;
            instructions::check_transition(&request)?;
        }
        let agent = self.agent_instructions(&request).await?;
        self.run_with_mode(request, controls, false, Some(tools), agent)
            .await
    }

    async fn run_title(
        &self,
        mut request: RunRequest,
        controls: RunControls,
    ) -> Result<BoxStream<'static, Result<AgentEvent, HarnessError>>, HarnessError> {
        request.instructions = None;
        request.resume = None;
        request.worktree = None;
        request.attachments.clear();
        request.model_options.clear();
        request.auto_approve = false;
        self.run_with_mode(request, controls, true, None, None)
            .await
    }
}

impl CodexHarness {
    /// The `developerInstructions` of a run that names an agent: its
    /// definition's instructions, then the Work Outline envelope. `None`
    /// when the run names no agent. Codex has no `--agent`, so Mast resolves
    /// the definition itself (see [`crate::agent_definition`]).
    async fn agent_instructions(&self, request: &RunRequest) -> Result<Option<String>, HarnessError> {
        if mast_proto::agent_option(&request.model_options).is_none() {
            return Ok(None);
        }
        let codex_dir = crate::agent_definition::codex_user_dir(self.account_home.as_deref());
        let Some(agent) =
            crate::agent_definition::resolve_for_request(self.id(), request, codex_dir).await?
        else {
            return Ok(None);
        };
        let composed = crate::agent_definition::compose(
            &agent,
            instructions::developer_instructions(request),
        );
        crate::agent_definition::require_channel_fits(
            self.id(),
            &agent,
            &self.instruction_support(),
            &composed,
        )?;
        Ok(Some(composed))
    }

    async fn run_with_mode(
        &self,
        mut request: RunRequest,
        controls: RunControls,
        title_only: bool,
        agent_tools: Option<crate::AgentToolsInjection>,
        agent_instructions: Option<String>,
    ) -> Result<BoxStream<'static, Result<AgentEvent, HarnessError>>, HarnessError> {
        let exe = self.resolve_executable()?;
        // `auto_approve` (yolo): danger-full-access + approvalPolicy "never"
        // (set below) — codex's --dangerously-bypass-approvals-and-sandbox
        // equivalent. This also sidesteps codex ≤0.144.x's workspace-write
        // bug where a linked worktree on a slash-named branch derives a
        // malformed mount that kills every command. Without `auto_approve`
        // the request's own sandbox level is honored and approvals are
        // "on-request" (see [`approval_policy_for`]).
        // A `read-only` request is never widened by auto-approve: it keeps
        // its sandbox, and auto-approve only turns prompts off (policy
        // "never"; escalations fail instead of asking). Its stray approval
        // requests still go to the input bridge rather than being accepted.
        // Auto-approve widens the sandbox below; the worker scrub follows what
        // was asked for, so an Auto worker is still scrubbed.
        if !title_only && controls.context_profile.as_ref().is_some_and(context_profile::restricts_writes) {
            request.restrict_to_read_only();
        }
        let requested_sandbox = request.sandbox;
        request.sandbox = effective_sandbox(&request, title_only);
        let mut cmd = Command::new(&exe);
        cmd.arg("app-server");
        crate::compose_child_path(&mut cmd, &exe);
        self.apply_home(&mut cmd);
        crate::export_scheduled_task(&mut cmd, crate::ScheduledEnv::of(&request));
        crate::account_home::scrub_worker_env(
            &mut cmd,
            HarnessId::Codex,
            self.account_home.as_deref(),
            requested_sandbox,
            agent_tools.as_ref(),
        );
        if !request.cwd.is_empty() {
            cmd.current_dir(&request.cwd);
        }
        cmd.stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .kill_on_drop(true);
        let mut child = crate::process::spawn(&mut cmd).map_err(|e| {
            if e.kind() == std::io::ErrorKind::NotFound {
                HarnessError::NotInstalled(crate::executable::binary_hint(&exe))
            } else {
                HarnessError::Io(e)
            }
        })?;

        let stdin = child
            .stdin
            .take()
            .ok_or_else(|| HarnessError::Protocol("codex child has no stdin".into()))?;
        let stdout = child
            .stdout
            .take()
            .ok_or_else(|| HarnessError::Protocol("codex child has no stdout".into()))?;
        let stderr_tail = crate::StderrTail::default();
        if let Some(stderr) = child.stderr.take() {
            let tail = stderr_tail.clone();
            tokio::spawn(async move {
                let mut lines = tokio::io::BufReader::new(stderr).lines();
                while let Ok(Some(line)) = lines.next_line().await {
                    tracing::debug!(target: "mast_harness::codex", "stderr: {line}");
                    tail.push(&line);
                }
            });
        }

        let (client, incoming) = RpcClient::new(stdin, stdout);
        let (event_tx, event_rx) = mpsc::channel::<Result<AgentEvent, HarnessError>>(256);
        let request = context::within_model_limit(request, self.account_home.as_deref());
        tokio::spawn(run_session(Session {
            title_only,
            child,
            client,
            incoming,
            event_tx,
            controls,
            request,
            agent_tools,
            agent_instructions,
            interrupt_grace: self.interrupt_grace,
            kill_grace: self.kill_grace,
            stderr_tail,
            account_home: self.account_home.clone(),
        }));

        Ok(futures::stream::unfold(event_rx, |mut rx| async move {
            rx.recv().await.map(|ev| (ev, rx))
        })
        .boxed())
    }
}

// ---------------------------------------------------------------------------
// Session
// ---------------------------------------------------------------------------

struct Session {
    title_only: bool,
    child: Child,
    client: RpcClient,
    incoming: mpsc::Receiver<Incoming>,
    event_tx: mpsc::Sender<Result<AgentEvent, HarnessError>>,
    controls: RunControls,
    request: RunRequest,
    /// The Mast MCP server for this thread (Chats in a Space only).
    agent_tools: Option<crate::AgentToolsInjection>,
    /// A named agent's `developerInstructions` (envelope included), which
    /// replace the envelope-only value.
    agent_instructions: Option<String>,
    interrupt_grace: Duration,
    kill_grace: Duration,
    /// Rolling stderr tail for the crash message on an unexpected exit.
    stderr_tail: crate::StderrTail,
    /// The owning account's home, for its model-info cache.
    account_home: Option<PathBuf>,
}

/// Turn-routing state (port of codex.ts's activeTurnId/completedTurnIds): the
/// `turn/start` response and the turn lifecycle notifications are separate
/// app-server messages that may arrive in either order — never revive a turn
/// that `turn/completed` already declared finished.
#[derive(Default)]
struct TurnRouter {
    active: Option<String>,
    completed: VecDeque<String>,
}

impl TurnRouter {
    fn is_completed(&self, id: &str) -> bool {
        self.completed.iter().any(|c| c == id)
    }

    fn note_started(&mut self, id: String) {
        if id.is_empty() || self.is_completed(&id) {
            return;
        }
        // A replacement `turn/started` is authoritative evidence that a stale
        // active turn is over, even if its completion notification was lost.
        if let Some(prev) = self.active.take()
            && prev != id
        {
            self.remember_completed(prev);
        }
        self.active = Some(id);
    }

    fn note_completed(&mut self, id: &str) {
        if id.is_empty() {
            return;
        }
        self.remember_completed(id.to_owned());
        if self.active.as_deref() == Some(id) {
            self.active = None;
        }
    }

    /// Adopt a turn id from a `turn/start` RESPONSE (the notification is
    /// allowed to beat it).
    fn adopt_started(&mut self, id: String) {
        self.active = (!id.is_empty() && !self.is_completed(&id)).then_some(id);
    }

    fn remember_completed(&mut self, id: String) {
        self.completed.push_back(id);
        // Bounded so a months-long persistent session can't grow it forever.
        while self.completed.len() > 32 {
            self.completed.pop_front();
        }
    }
}

/// The sandbox a run gets: title runs and read-only requests stay read-only;
/// otherwise auto-approve (yolo) widens to full access.
fn effective_sandbox(request: &RunRequest, title_only: bool) -> mast_proto::SandboxLevel {
    if title_only || request.sandbox == mast_proto::SandboxLevel::ReadOnly {
        mast_proto::SandboxLevel::ReadOnly
    } else if request.auto_approve {
        mast_proto::SandboxLevel::DangerFullAccess
    } else {
        request.sandbox
    }
}

/// The wire approval policy. `"never"` for yolo runs and the read-only title
/// run; `"on-request"` otherwise — codex's standard "Auto" preset: commands
/// run in the sandbox and only sandbox escalations ask. (`"untrusted"` would
/// prompt for every non-read-only command, which is the noise yolo mode was
/// introduced to avoid.) Both words verified against codex-cli 0.154.0.
fn approval_policy_for(auto_approve: bool, title_only: bool) -> &'static str {
    if auto_approve || title_only {
        "never"
    } else {
        "on-request"
    }
}

fn new_message_id() -> String {
    uuid::Uuid::new_v4().to_string()
}

/// Rotate the assistant message id; returns (previous, next).
fn rotate(id: &mut String) -> (String, String) {
    let prev = std::mem::replace(id, new_message_id());
    (prev, id.clone())
}

fn normalize_authentication_event(ev: &mut AgentEvent) {
    match ev {
        AgentEvent::Error { message, .. } | AgentEvent::Done { error: Some(message), .. } => {
            *message = normalize::authentication_error_message(std::mem::take(message));
        }
        AgentEvent::Subagent { event, .. } => normalize_authentication_event(event),
        _ => {}
    }
}

/// Tag a Codex error that says the workspace or plan is out of credits or at
/// its usage limit with the account-wide `usage_limit` code (the same code
/// Cursor uses), so the engine can hand the work to another harness. Only a
/// code-less top-level error is tagged; the wording is Codex's own.
fn classify_usage_limit(ev: &mut AgentEvent) {
    if let AgentEvent::Error { message, code: code @ None, .. } = ev {
        let lower = message.to_ascii_lowercase();
        if lower.contains("out of credits")
            || lower.contains("hit your usage limit")
            || lower.contains("reached your usage limit")
            || lower.contains("usage limit reached")
        {
            *code = Some("usage_limit".into());
        }
    }
}

async fn send(tx: &mpsc::Sender<Result<AgentEvent, HarnessError>>, mut ev: AgentEvent) -> bool {
    normalize_authentication_event(&mut ev);
    classify_usage_limit(&mut ev);
    tx.send(Ok(ev)).await.is_ok()
}

/// `turn/start` and return the new turn id from the response.
async fn start_turn(client: &RpcClient, params: Value) -> Result<String, HarnessError> {
    let started = client.request("turn/start", params).await?;
    Ok(started["turn"]["id"].as_str().unwrap_or("").to_owned())
}

/// Service tier rides thread-start and every turn (mirrors the Codex IDE
/// client). "default" means Standard — omit it entirely.
fn service_tier(request: &RunRequest) -> Option<String> {
    request
        .model_options
        .get("serviceTier")
        .and_then(Value::as_str)
        .filter(|t| *t != "default")
        .map(str::to_owned)
}

/// `thread/start` params. `auto_approve` (and the title run, which is
/// read-only with no tools to approve) is yolo: policy "never", so the wire
/// never surfaces approvals ("on-request" on an unattended run turned every
/// command into a yes/no question — user report: "asking me for approval at
/// every step"). A run without `auto_approve` uses "on-request" + the
/// request's sandbox: the model works inside the sandbox and only ESCALATIONS
/// (writes outside the workspace, network, unsandboxed commands) reach
/// `handle_server_request` → `request_input`.
///
/// Work Outline instructions ride `developerInstructions` here, so the
/// resume params ([`thread_resume_params`]) re-supply the identical value.
fn thread_start_params(request: &RunRequest, title_only: bool) -> serde_json::Map<String, Value> {
    let mut p = serde_json::Map::new();
    if title_only {
        p.insert("baseInstructions".into(), crate::TITLE_INSTRUCTIONS.into());
        p.insert(
            "developerInstructions".into(),
            crate::TITLE_INSTRUCTIONS.into(),
        );
        p.insert("ephemeral".into(), true.into());
        p.insert(
            "config".into(),
            json!({
                "project_doc_max_bytes": 0,
                "web_search": "disabled",
                "features.shell_tool": false,
                "features.apply_patch_freeform": false,
                "features.multi_agent": false,
                "features.apps": false,
                "features.multi_agent_v2": false,
                "agents.enabled": false,
                "features.browser_use": false,
                "features.computer_use": false,
                "features.js_repl": false,
                "features.image_generation": false,
                "features.memories": false
            }),
        );
    } else if let Some(text) = instructions::developer_instructions(request) {
        p.insert("developerInstructions".into(), text.into());
    }
    p.insert("cwd".into(), Value::String(request.cwd.clone()));
    p.insert(
        "approvalPolicy".into(),
        approval_policy_for(request.auto_approve, title_only).into(),
    );
    p.insert("sandbox".into(), sandbox_mode(request.sandbox).into());
    if let Some(model) = &request.model {
        p.insert("model".into(), Value::String(model.clone()));
    }
    if let Some(tier) = service_tier(request) {
        p.insert("serviceTier".into(), Value::String(tier));
    }
    if !title_only
        && let Some(tokens) = context::selected(request) {
        p.entry("config").or_insert_with(|| json!({}))["model_context_window"] = json!(tokens);
    }
    p
}

/// Compact an autonomous run early through Codex's own
/// `model_auto_compact_token_limit`, at the share of its selected window that
/// every harness uses. With no selected window the model's own default window
/// applies; Codex keeps its default only when that is unknown too.
fn with_autocompact(
    params: &mut serde_json::Map<String, Value>,
    request: &RunRequest,
    tools: Option<&crate::AgentToolsInjection>,
    account_home: Option<&std::path::Path>,
) {
    if !tools.is_some_and(|tools| tools.autonomous_leaf) {
        return;
    }
    let Some(window) = context::effective_window(request, account_home) else {
        return;
    };
    params
        .entry("config")
        .or_insert_with(|| json!({}))["model_auto_compact_token_limit"] =
        json!(crate::compaction::threshold_tokens(window));
}

/// Add the Mast MCP server to one thread through the `config` override
/// layer (dotted `mcp_servers.mast-agent.*` keys), leaving the user's
/// `~/.codex/config.toml` servers untouched. A no-op without an injection.
fn with_agent_tools(
    params: &mut serde_json::Map<String, Value>,
    tools: Option<&crate::AgentToolsInjection>,
) {
    let Some(tools) = tools else {
        return;
    };
    let config = params
        .entry("config")
        .or_insert_with(|| Value::Object(serde_json::Map::new()));
    if !config.is_object() {
        *config = Value::Object(serde_json::Map::new());
    }
    if let Some(config) = config.as_object_mut() {
        config.extend(tools.codex_config_overrides());
    }
}

/// Keep the user's own `mast mcp` servers from `<codex_dir>/config.toml` out
/// of a thread that carries the injected Mast server, through
/// `mcp_servers.<name>.enabled = false` in the thread's own `config` layer
/// (see [`crate::user_mast_servers`]).
fn without_user_mast_servers(
    params: &mut serde_json::Map<String, Value>,
    tools: Option<&crate::AgentToolsInjection>,
    codex_dir: Option<&std::path::Path>,
) {
    let Some(tools) = tools.filter(|tools| !tools.keep_user_mast_servers) else {
        return;
    };
    let names = crate::user_mast_servers::read_codex_user_mast_servers(codex_dir, &tools.server_name);
    if names.is_empty() {
        return;
    }
    let config = params
        .entry("config")
        .or_insert_with(|| Value::Object(serde_json::Map::new()));
    if !config.is_object() {
        *config = Value::Object(serde_json::Map::new());
    }
    if let Some(config) = config.as_object_mut() {
        config.extend(crate::user_mast_servers::codex_disable_overrides(&names));
    }
}

/// A named agent's composed instructions replace the envelope-only
/// `developerInstructions`. They ride the start params, so every
/// `thread/resume` re-supplies them too.
fn with_agent_instructions(params: &mut serde_json::Map<String, Value>, text: Option<&str>) {
    if let Some(text) = text {
        params.insert("developerInstructions".into(), text.into());
    }
}

/// `thread/resume` params: the start params (instructions included, so the
/// session's exact applied revision is always re-supplied) plus the thread id.
fn thread_resume_params(
    start: &serde_json::Map<String, Value>,
    thread_id: &str,
) -> serde_json::Map<String, Value> {
    let mut p = start.clone();
    p.insert("threadId".into(), Value::String(thread_id.to_owned()));
    p
}

/// The per-run event loop: one task multiplexing app-server messages, the
/// steering mailbox, the interrupt token, and consumer liveness.
async fn run_session(session: Session) {
    let Session {
        title_only,
        mut child,
        client,
        mut incoming,
        event_tx,
        controls,
        request,
        agent_tools,
        agent_instructions,
        interrupt_grace,
        kill_grace,
        stderr_tail,
        account_home,
    } = session;
    let RunControls {
        request_input,
        mut steering,
        interrupt,
        context_profile,
        ..
    } = controls;
    let request_input = Arc::new(request_input);

    // ---- wire params ------------------------------------------------------
    // `auto_approve` (and the title run, which is read-only with no tools to
    // approve) is yolo: policy "never", so the wire never surfaces approvals
    // ("on-request" on an unattended run turned every command into a yes/no
    // question — user report: "asking me for approval at every step"). A
    // run without `auto_approve` uses "on-request" + the request's sandbox:
    // the model works inside the sandbox and only ESCALATIONS (writes outside
    // the workspace, network, unsandboxed commands) reach
    // `handle_server_request` → `request_input`.
    let approval_policy = approval_policy_for(request.auto_approve, title_only);
    let effort = to_effort(request.reasoning);
    let service_tier = service_tier(&request);
    let mut start_params = thread_start_params(&request, title_only);
    with_agent_instructions(&mut start_params, agent_instructions.as_deref());
    let profile = context_profile.as_ref().filter(|_| !title_only);
    if let Some(profile) = profile {
        context_profile::apply(&mut start_params, profile);
    }
    if !title_only {
        context_profile::apply_launch_policy(
            &mut start_params,
            profile,
            agent_tools.as_ref().and_then(|tools| tools.tool_policy.as_ref()),
        );
    }
    let mcp_tools = crate::context_profile::injected_server(profile, agent_tools.as_ref());
    with_agent_tools(&mut start_params, mcp_tools);
    without_user_mast_servers(
        &mut start_params,
        mcp_tools,
        crate::agent_definition::codex_user_dir(account_home.as_deref()).as_deref(),
    );
    if !title_only {
        with_autocompact(&mut start_params, &request, agent_tools.as_ref(), account_home.as_deref());
    }

    // ---- handshake + thread + first turn (interruptible) ------------------
    let setup = async {
        client
            .request(
                "initialize",
                json!({
                    "clientInfo": {
                        "name": "mast-native",
                        "title": "Mast",
                        "version": env!("CARGO_PKG_VERSION"),
                    },
                    "capabilities": { "experimentalApi": true },
                }),
            )
            .await?;
        client.notify("initialized", None);

        let mut start_params = start_params.clone();
        if title_only || profile.is_some_and(|p| p.servers.is_some() || p.capabilities.is_some()) {
            // An empty table merges with the user's configuration. Disable
            // each excluded server explicitly in the thread override layer.
            let config = client
                .request("config/read", json!({"includeLayers": false, "cwd": request.cwd}))
                .await?;
            let servers = config["config"]["mcp_servers"].as_object();
            if let Some(servers) = servers {
                let overrides = start_params.entry("config").or_insert_with(|| json!({}));
                for name in servers.keys() {
                    if title_only || profile.is_some_and(|p| !crate::context_profile::allows_server(p, name)) {
                        overrides[format!("mcp_servers.{name}.enabled")] = false.into();
                    }
                }
            }
            if let Some(profile) = profile {
                context_profile::warn_missing_servers(profile, servers, mcp_tools);
            }
        }
        let thread = if let Some(resume) = &request.resume {
            let p = thread_resume_params(&start_params, resume);
            match client.request("thread/resume", Value::Object(p)).await {
                Ok(thread) => thread,
                // A missing/foreign rollout falls back to a fresh thread.
                Err(e) => {
                    tracing::debug!(
                        target: "mast_harness::codex",
                        "thread/resume failed (starting fresh): {e}"
                    );
                    client
                        .request("thread/start", Value::Object(start_params.clone()))
                        .await?
                }
            }
        } else {
            client
                .request("thread/start", Value::Object(start_params.clone()))
                .await?
        };
        let thread_id = thread["thread"]["id"].as_str().unwrap_or("").to_owned();
        let mut children = subagents::Subagents::new(thread_id.clone());
        children.restore(&thread["thread"]);
        Ok::<_, HarnessError>((thread_id, children))
    };
    let (thread_id, mut children) = tokio::select! {
        res = setup => match res {
            Ok(thread_id) => thread_id,
            Err(e) => {
                let _ = event_tx
                    .send(Ok(AgentEvent::Done {
                        status: DoneStatus::Errored,
                        result: None,
                        error: Some(normalize::authentication_error_message(e.to_string())),
                        session_id: None,
                    }))
                    .await;
                shutdown_child(&mut child, kill_grace).await;
                return;
            }
        },
        _ = interrupt.cancelled() => {
            let _ = event_tx
                .send(Ok(AgentEvent::Done {
                    status: DoneStatus::Interrupted,
                    result: None,
                    error: None,
                    session_id: None,
                }))
                .await;
            shutdown_child(&mut child, kill_grace).await;
            return;
        }
    };

    let writable_roots = if request.sandbox == mast_proto::SandboxLevel::WorkspaceWrite {
        let cwd = request.cwd.clone();
        tokio::task::spawn_blocking(move || git_writable_roots(&cwd))
            .await
            .unwrap_or_default()
    } else {
        Vec::new()
    };
    let turn_params = |text: &str| -> Value {
        let mut p = serde_json::Map::new();
        p.insert("threadId".into(), Value::String(thread_id.clone()));
        p.insert("input".into(), json!([{ "type": "text", "text": text }]));
        p.insert("approvalPolicy".into(), approval_policy.into());
        p.insert(
            "sandboxPolicy".into(),
            sandbox_policy_value(request.sandbox, &writable_roots),
        );
        // Reasoning summaries stream (`item/reasoning/summaryTextDelta`) only
        // when asked for — without this codex "thinks" in silence for minutes:
        // nothing renders and the UI's 45s staleness gate flips Working off
        // (user report: "not streaming, doesn't say it's working").
        p.insert("summary".into(), "auto".into());
        if let Some(model) = &request.model {
            p.insert("model".into(), Value::String(model.clone()));
        }
        if let Some(effort) = effort {
            p.insert("effort".into(), effort.into());
        }
        if let Some(tier) = &service_tier {
            p.insert("serviceTier".into(), Value::String(tier.clone()));
        }
        Value::Object(p)
    };

    let mut assistant_message_id = new_message_id();
    if !send(
        &event_tx,
        AgentEvent::SessionStarted {
            harness: HarnessId::Codex,
            model: request.model.clone().unwrap_or_default(),
            tools: Vec::new(),
            cwd: request.cwd.clone(),
            session_id: thread_id.clone(),
            assistant_message_id: assistant_message_id.clone(),
            chat_id: None,
            space_id: None,
        },
    )
    .await
    {
        shutdown_child(&mut child, kill_grace).await;
        return;
    }

    let mut router = TurnRouter::default();
    match start_turn(&client, turn_params(&request.prompt)).await {
        Ok(id) => router.adopt_started(id),
        Err(e) => {
            let _ = event_tx
                .send(Ok(AgentEvent::Done {
                    status: DoneStatus::Errored,
                    result: None,
                    error: Some(normalize::authentication_error_message(e.to_string())),
                    session_id: Some(thread_id.clone()),
                }))
                .await;
            shutdown_child(&mut child, kill_grace).await;
            return;
        }
    }

    // ---- main loop --------------------------------------------------------
    // Deltas seen per agent-message item, so a model that never streams
    // (item/completed only) still emits its text exactly once.
    let mut streamed_text: HashSet<String> = HashSet::new();
    let mut reasoning_streams: HashMap<String, ReasoningStream> = HashMap::new();
    // Token usage is held until the turn ends, emitted just before Done.
    let mut pending_usage: Option<AgentEvent> = None;
    let mut usage_tracker = usage::UsageTracker::default();
    // Steers whose `turn/steer` lost the turn-completed race; delivered as the
    // next `turn/start` when the expected turn's end notification arrives.
    let mut queued_steers: VecDeque<String> = VecDeque::new();
    let mut steering_open = true;
    let mut interrupted = false;
    let mut interrupt_sent = false;
    // A Done has been emitted for the turn currently/last in flight.
    let mut done_current = false;
    let mut done_after_interrupt = false;
    let mut escalation: Option<tokio::task::JoinHandle<()>> = None;
    // Approval prompts outlive the loop iteration that spawned them; they stop
    // waiting when the session ends (dropping the guard cancels the token).
    let approvals_done = CancellationToken::new();
    let _approvals_guard = approvals_done.clone().drop_guard();
    // fileChange item id → affected paths and their access, for approval
    // prompts (see [`ApprovalCtx::file_paths`]). Recorded for every thread,
    // before routing.
    let mut file_change_paths: HashMap<String, Vec<FileChange>> = HashMap::new();
    let run_read_only = request.sandbox == mast_proto::SandboxLevel::ReadOnly;
    let run_cwd = (!request.cwd.is_empty()).then(|| request.cwd.clone());

    'main: loop {
        tokio::select! {
            inc = incoming.recv() => match inc {
                Some(Incoming::Notification { method, params }) => {
                if matches!(method.as_str(), "item/started" | "item/completed") {
                    let item = params.get("item").unwrap_or(&Value::Null);
                    if matches!(item_type(item), "fileChange" | "file_change") {
                        let id = item.get("id").and_then(Value::as_str).unwrap_or("").to_owned();
                        if method == "item/started" {
                            if file_change_paths.len() >= 256 {
                                file_change_paths.clear();
                            }
                            file_change_paths.insert(id, file_changes(item.get("changes")));
                        }
                        // A request can land just after its item completes
                        // (declined items complete instantly), so entries
                        // are evicted by the size cap, not on completion.
                    }
                }
                // Foreign-thread traffic FIRST: a child thread's turn/thread
                // bookkeeping must never reach the parent turn router below
                // (a child's turn/completed would settle the PARENT turn).
                if let Some(nthread) = notification_thread_id(&method, &params)
                    && !nthread.is_empty()
                    && nthread != thread_id
                {
                    match route_child_notification(&method) {
                        ChildRoute::Parent => {
                            // Unknown/parent-owned: fall through so a codex
                            // update degrades to "the parent sees it",
                            // never silent loss.
                        }
                        ChildRoute::Consumed => continue,
                        ChildRoute::Subagent => {
                            for event in children.notification(&nthread, &method, &params) {
                                if !send(&event_tx, event).await {
                                    break 'main;
                                }
                            }
                            continue;
                        }
                    }
                }
                match method.as_str() {
                    "turn/started" => router.note_started(turn_id(&params)),

                    "item/agentMessage/delta" => {
                        streamed_text.insert(item_id(&params));
                        if let Some(text) = delta_text(&params)
                            && !send(&event_tx, AgentEvent::TextDelta { text }).await
                        {
                            break 'main;
                        }
                    }

                    "item/reasoning/textDelta" | "item/reasoning/summaryTextDelta"
                    | "item/reasoning/summaryPartAdded" => {
                        for event in reasoning_streams.entry(thread_id.clone()).or_default()
                            .map(&method, &params)
                        {
                            if !send(&event_tx, event).await {
                                break 'main;
                            }
                        }
                    }

                    "item/started" | "item/completed" => {
                        let phase = if method == "item/started" {
                            Phase::Started
                        } else {
                            Phase::Completed
                        };
                        let item = params.get("item").unwrap_or(&Value::Null);
                        for event in usage_tracker.tool_diagnostics(&method, item) {
                            if !send(&event_tx,event).await { break 'main; }
                        }
                        if matches!(item_type(item), "agentMessage" | "agent_message") {
                            if phase == Phase::Completed {
                                // Fallback for non-streamed messages only.
                                let id = item.get("id").and_then(Value::as_str).unwrap_or("");
                                let text = item.get("text").and_then(Value::as_str).unwrap_or("");
                                if !streamed_text.contains(id)
                                    && !text.is_empty()
                                    && !send(&event_tx, AgentEvent::TextDelta { text: text.into() }).await
                                {
                                    break 'main;
                                }
                                // Codex emits several assistant messages per
                                // turn (commentary, final answer); their
                                // deltas carry no separator, so consecutive
                                // messages rendered concatenated
                                // ("…waiting.Beta's 90-second…" — live
                                // finding). Close each message as a
                                // paragraph.
                                if !send(
                                    &event_tx,
                                    AgentEvent::TextDelta {
                                        text: "\n\n".into(),
                                    },
                                )
                                .await
                                {
                                    break 'main;
                                }
                                // Deltas are token chunks, not steering
                                // boundaries: the completed item is the
                                // provider-authoritative end of the text part.
                                let (prev, _next) = rotate(&mut assistant_message_id);
                                if !send(
                                    &event_tx,
                                    AgentEvent::AssistantMessageCompleted {
                                        assistant_message_id: prev,
                                    },
                                )
                                .await
                                {
                                    break 'main;
                                }
                            }
                        } else {
                            for ev in children.parent_item(phase, item) {
                                if !send(&event_tx, ev).await {
                                    break 'main;
                                }
                            }
                        }
                    }

                    "thread/tokenUsage/updated" => {
                        for measurement in usage_tracker.observe(&params) {
                            if !send(&event_tx, measurement).await { break 'main; }
                        }
                        if let Some(usage) = normalize::context_usage_event(&params)
                            && !send(&event_tx, usage).await { break 'main; }
                        if let Some(usage) = usage_event(&params) {
                            pending_usage = Some(usage);
                        }
                    }

                    "thread/compacted" => {
                        if !send(&event_tx, usage_tracker.compaction(&params)).await {
                            break 'main;
                        }
                    }

                    "turn/completed" => {
                        let id = turn_id(&params);
                        router.note_completed(&id);
                        // Item ids never span turns; without this the set grew
                        // one entry per message for a persistent session's life.
                        streamed_text.clear();
                        if let Some(usage) = pending_usage.take()
                            && !send(&event_tx, usage).await
                        {
                            break 'main;
                        }
                        let error = turn_error_message(&params).or_else(|| {
                            (params
                                .pointer("/turn/status")
                                .and_then(Value::as_str)
                                == Some("failed"))
                            .then(|| "Codex turn failed".to_owned())
                        });
                        let status = if interrupted {
                            DoneStatus::Interrupted
                        } else if error.is_some() {
                            DoneStatus::Errored
                        } else {
                            DoneStatus::Completed
                        };
                        done_current = true;
                        if !send(
                            &event_tx,
                            AgentEvent::Done {
                                status,
                                result: None,
                                error,
                                session_id: Some(thread_id.clone()),
                            },
                        )
                        .await
                        {
                            break 'main;
                        }
                        if interrupted {
                            done_after_interrupt = true;
                            break 'main;
                        }
                        // Persistent session: a steer that lost the race with
                        // this turn's end becomes the next turn now; otherwise
                        // stay alive for the mailbox — the caller owns teardown.
                        if let Some(text) = queued_steers.pop_front() {
                            if !steer_as_new_turn(
                                &client,
                                turn_params(&text),
                                &mut router,
                                &event_tx,
                                &mut assistant_message_id,
                                &mut done_current,
                            )
                            .await
                            {
                                break 'main;
                            }
                        } else if !steering_open {
                            break 'main;
                        }
                    }

                    "turn/failed" => {
                        router.note_completed(&turn_id(&params));
                        if let Some(usage) = pending_usage.take()
                            && !send(&event_tx, usage).await
                        {
                            break 'main;
                        }
                        done_current = true;
                        if interrupted {
                            done_after_interrupt = true;
                        }
                        let _ = send(
                            &event_tx,
                            AgentEvent::Done {
                                status: if interrupted {
                                    DoneStatus::Interrupted
                                } else {
                                    DoneStatus::Errored
                                },
                                result: None,
                                error: Some(
                                    turn_error_message(&params)
                                        .unwrap_or_else(|| "Codex turn failed".into()),
                                ),
                                session_id: Some(thread_id.clone()),
                            },
                        )
                        .await;
                        break 'main;
                    }

                    "turn/aborted" => {
                        router.note_completed(&turn_id(&params));
                        done_current = true;
                        if interrupted {
                            done_after_interrupt = true;
                        }
                        let _ = send(
                            &event_tx,
                            AgentEvent::Done {
                                status: DoneStatus::Interrupted,
                                result: None,
                                error: None,
                                session_id: Some(thread_id.clone()),
                            },
                        )
                        .await;
                        break 'main;
                    }

                    "error" => {
                        // 0.146.x nests it (`params.error.message`); older
                        // builds were flat (`params.message`) — accept both.
                        let message = params
                            .pointer("/error/message")
                            .and_then(Value::as_str)
                            .or_else(|| params.get("message").and_then(Value::as_str))
                            .unwrap_or("Codex error")
                            .to_owned();
                        if !send(&event_tx, AgentEvent::Error { message, code: None, resets_at: None }).await {
                            break 'main;
                        }
                    }

                    // thread/status, mcpServer startup, account noise, … —
                    // unknown notification methods are tolerated by design.
                    _ => {}
                }
                }

                Some(Incoming::Request { id, method, params }) => {
                    handle_server_request(
                        &client,
                        id,
                        &method,
                        &params,
                        request.auto_approve
                            && request.sandbox != mast_proto::SandboxLevel::ReadOnly,
                        &request_input,
                        &ApprovalCtx {
                            event_tx: &event_tx,
                            root_thread: &thread_id,
                            file_paths: &file_change_paths,
                            done: &approvals_done,
                            read_only: run_read_only,
                            cwd: run_cwd.as_deref(),
                        },
                    ).await;
                }

                // stdout EOF or reader gone: the app server exited.
                Some(Incoming::Eof) | None => break 'main,
            },

            steer = steering.recv(), if steering_open && !interrupted => match steer {
                Some(msg) => {
                    let text = msg.prompt;
                    if let Some(expected) = router.active.clone() {
                        let steer_params = json!({
                            "threadId": thread_id,
                            "expectedTurnId": expected,
                            "input": [{ "type": "text", "text": text }],
                        });
                        match client.request("turn/steer", steer_params).await {
                            Ok(_) => {
                                let (prev, next) = rotate(&mut assistant_message_id);
                                if !send(
                                    &event_tx,
                                    AgentEvent::Steered {
                                        assistant_message_id: Some(prev),
                                        next_assistant_message_id: Some(next),
                                    },
                                )
                                .await
                                {
                                    break 'main;
                                }
                            }
                            // A failed `turn/steer` does NOT mean the text is
                            // bad: most commonly the active turn finished
                            // between the UI send and this request. Queue it
                            // for redelivery as the next `turn/start` when the
                            // expected turn's end arrives (also the safe
                            // fallback for older Codex without steering).
                            Err(e) => {
                                tracing::debug!(
                                    target: "mast_harness::codex",
                                    "turn/steer rejected (queued as next turn): {e}"
                                );
                                if router.active.as_deref() == Some(expected.as_str())
                                    && !router.is_completed(&expected)
                                {
                                    queued_steers.push_back(text);
                                } else if !steer_as_new_turn(
                                    &client,
                                    turn_params(&text),
                                    &mut router,
                                    &event_tx,
                                    &mut assistant_message_id,
                                    &mut done_current,
                                )
                                .await
                                {
                                    break 'main;
                                }
                            }
                        }
                    } else if !steer_as_new_turn(
                        &client,
                        turn_params(&text),
                        &mut router,
                        &event_tx,
                        &mut assistant_message_id,
                        &mut done_current,
                    )
                    .await
                    {
                        break 'main;
                    }
                }
                None => {
                    // Mailbox closed (the caller's graceful idle-reap): finish
                    // once nothing is in flight — mirrors codex.ts's steer loop
                    // `finish()` on a null take.
                    steering_open = false;
                    if router.active.is_none() && queued_steers.is_empty() {
                        break 'main;
                    }
                }
            },

            _ = interrupt.cancelled(), if !interrupt_sent => {
                interrupt_sent = true;
                interrupted = true;
                if let Some(turn) = router.active.clone() {
                    let client = client.clone();
                    let thread = thread_id.clone();
                    tokio::spawn(async move {
                        if let Err(e) = client
                            .request("turn/interrupt", json!({ "threadId": thread, "turnId": turn }))
                            .await
                        {
                            tracing::debug!(
                                target: "mast_harness::codex",
                                "turn/interrupt failed (escalation will reap): {e}"
                            );
                        }
                    });
                    // Escalate if the app server doesn't wind down (turn/aborted)
                    // within the grace periods: SIGTERM, then SIGKILL.
                    if let Some(pid) = crate::process::signal_target(&child) {
                        escalation = Some(tokio::spawn(async move {
                            tokio::time::sleep(interrupt_grace).await;
                            send_signal(&pid, Signal::Term);
                            tokio::time::sleep(kill_grace).await;
                            send_signal(&pid, Signal::Kill);
                        }));
                    }
                } else {
                    // Idle between turns: nothing to interrupt — the terminal
                    // bookkeeping below still guarantees Done { Interrupted }.
                    break 'main;
                }
            },

            _ = event_tx.closed() => break 'main,
        }
    }

    // Terminal bookkeeping: never end the stream without a Done unless the
    // consumer already hung up.
    if !event_tx.is_closed() {
        if interrupted && !done_after_interrupt {
            let _ = event_tx
                .send(Ok(AgentEvent::Done {
                    status: DoneStatus::Interrupted,
                    result: None,
                    error: None,
                    session_id: Some(thread_id.clone()),
                }))
                .await;
        } else if !interrupted && !done_current {
            // A child KILLED mid-turn (OS memory pressure, `killall codex`)
            // must not read as a silent success — codex.ts's signal-death
            // handling, reduced to the turn-in-flight case.
            let status = child.try_wait().ok().flatten();
            let _ = event_tx
                .send(Ok(AgentEvent::Done {
                    status: DoneStatus::Errored,
                    result: None,
                    error: Some(crate::crash_message(
                        "codex app-server",
                        status,
                        &stderr_tail,
                    )),
                    session_id: Some(thread_id.clone()),
                }))
                .await;
        }
    }

    shutdown_child(&mut child, kill_grace).await;
    if let Some(handle) = escalation {
        handle.abort();
    }
}

/// Deliver a steer as a fresh `turn/start` on the same thread (the fallback
/// leg of the steer race, and the between-turns delivery path). Returns false
/// when the loop should end (turn/start failed or the consumer hung up).
async fn steer_as_new_turn(
    client: &RpcClient,
    params: Value,
    router: &mut TurnRouter,
    event_tx: &mpsc::Sender<Result<AgentEvent, HarnessError>>,
    assistant_message_id: &mut String,
    done_current: &mut bool,
) -> bool {
    match start_turn(client, params).await {
        Ok(id) => {
            router.adopt_started(id);
            *done_current = false;
            let (prev, next) = rotate(assistant_message_id);
            send(
                event_tx,
                AgentEvent::Steered {
                    assistant_message_id: Some(prev),
                    next_assistant_message_id: Some(next),
                },
            )
            .await
        }
        Err(e) => {
            let _ = send(
                event_tx,
                AgentEvent::Error {
                    code: None, resets_at: None, message: format!("Steering failed: {e}"),
                },
            )
            .await;
            false
        }
    }
}

// ---------------------------------------------------------------------------
// Approvals (approval-as-input parity with zeron's UX)
// ---------------------------------------------------------------------------

type RequestInputFn = Box<
    dyn Fn(Vec<UserInputQuestion>) -> tokio::sync::oneshot::Receiver<Vec<UserInputAnswer>>
        + Send
        + Sync,
>;

/// Session context an approval needs beyond the request itself.
struct ApprovalCtx<'a> {
    event_tx: &'a mpsc::Sender<Result<AgentEvent, HarnessError>>,
    /// The parent thread; a request from any other thread is a subagent's.
    root_thread: &'a str,
    /// `fileChange` item id → changes, from the item's `item/started` (0.154.0's
    /// `item/fileChange/requestApproval` carries only the item id).
    file_paths: &'a HashMap<String, Vec<FileChange>>,
    /// Cancelled when the session ends; pending approval tasks stop waiting.
    done: &'a CancellationToken,
    /// A read-only run: approvals are decided here, never asked (see
    /// [`read_only_verdict`]).
    read_only: bool,
    /// The run's working directory: relative paths resolve against it and it
    /// is the workspace root for [`file_permission`].
    cwd: Option<&'a str>,
}

/// The user's verdict on one approval question. `Gone` = the answer channel
/// was dropped (engine tore the run down): nobody is left to ask, so codex is
/// told to cancel the turn rather than retry something the user never saw.
enum Verdict {
    Accept,
    Decline,
    Gone,
}

/// Ask the user one yes/no question through the engine's input bridge. `None`
/// when the session ended while waiting (nothing left to reply to).
async fn ask_yes_no(
    request_input: Arc<RequestInputFn>,
    question: UserInputQuestion,
    done: CancellationToken,
) -> Option<Verdict> {
    // The engine's input bridge owns the `InputRequested`/`InputResolved`
    // lifecycle (it mints the request id the resolver is parked under);
    // emitting our own copy here doubled the doc's input part with an id
    // `respond_input` could never match. There is deliberately no wall-clock
    // timeout — same as the Claude path's AskUserQuestion and every other
    // harness's input bridge; the turn stays interruptible and steerable
    // while this waits (the main loop never blocks on it).
    let rx = (request_input)(vec![question.clone()]);
    let answers = tokio::select! {
        answers = rx => answers,
        _ = done.cancelled() => return None,
    };
    Some(match answers {
        Err(_) => Verdict::Gone,
        Ok(answers) => {
            match answers.iter().find(|a| a.question_id == question.id)
                .and_then(|a| a.labels.first()) {
                Some(label) if label.eq_ignore_ascii_case("yes") => Verdict::Accept,
                Some(label) if label.eq_ignore_ascii_case("no") => Verdict::Decline,
                _ => Verdict::Gone,
            }
        }
    })
}

/// Serve one server→client request. Approval requests round-trip through
/// `request_input` as a synthesized yes/no question (in a subtask so the
/// message loop keeps flowing); with `auto_approve` they're accepted outright
/// (belt to the wire-level `approvalPolicy: "never"`). Anything else is
/// rejected as unsupported so the server never wedges awaiting a reply.
///
/// Wire shapes (codex-cli 0.154.0, `generate-json-schema --experimental`):
/// `item/commandExecution/requestApproval` and `item/fileChange/requestApproval`
/// answer `{ decision: "accept" | "decline" | "cancel" | … }`
/// (`decline` = deny and continue the turn, `cancel` = deny and interrupt it);
/// `item/permissions/requestApproval` answers `{ permissions, scope }`.
/// Approvals from subagent child threads arrive on this same channel (the
/// app-server multiplexes every thread) and surface in the parent chat,
/// labelled as a subagent's.
async fn handle_server_request(
    client: &RpcClient,
    id: Value,
    method: &str,
    params: &Value,
    auto_approve: bool,
    request_input: &Arc<RequestInputFn>,
    ctx: &ApprovalCtx<'_>,
) {
    // A tool's user-input request (EXPERIMENTAL, codex 0.146.x) is a CONTENT
    // question, never auto-approvable — route it to the input bridge and
    // answer keyed by question id, `{ answers: { <id>: { answers: [..] } } }`.
    if method == "item/tool/requestUserInput" {
        let questions = user_input_questions(params);
        if questions.is_empty() {
            client.respond(&id, json!({ "answers": {} }));
            return;
        }
        let client = client.clone();
        let request_input = Arc::clone(request_input);
        tokio::spawn(async move {
            let asked: Vec<UserInputQuestion> = questions.iter().map(|(_, q)| q.clone()).collect();
            let answers = (request_input)(asked).await.unwrap_or_default();
            let mut by_id = serde_json::Map::new();
            for (wire_id, q) in &questions {
                let labels: Vec<Value> = answers
                    .iter()
                    .find(|a| a.question_id == q.id)
                    .map(|a| a.labels.iter().cloned().map(Value::String).collect())
                    .unwrap_or_default();
                by_id.insert(wire_id.clone(), json!({ "answers": labels }));
            }
            client.respond(&id, json!({ "answers": by_id }));
        });
        return;
    }
    if method == "mcpServer/elicitation/request" && !auto_approve {
        if params.get("serverName").and_then(Value::as_str) == Some("mast-agent") {
            client.respond(&id, elicitation_response(Verdict::Accept));
            return;
        }
        let question = elicitation_question(params);
        let client = client.clone();
        let request_input = Arc::clone(request_input);
        let done = ctx.done.clone();
        tokio::spawn(async move {
            if let Some(verdict) = ask_yes_no(request_input, question, done).await {
                client.respond(&id, elicitation_response(verdict));
            }
        });
        return;
    }
    let is_approval = matches!(
        method,
        "item/commandExecution/requestApproval"
            | "item/fileChange/requestApproval"
            | "item/permissions/requestApproval"
    );
    // Permission-profile grants only exist off the yolo path (policy "never"
    // never asks); keep the yolo branch's behavior exactly as it was.
    if !is_approval || (auto_approve && method == "item/permissions/requestApproval") {
        let server_name = params
            .get("serverName")
            .and_then(Value::as_str)
            .unwrap_or("unknown");
        tracing::info!(
            target: "mast_harness::codex",
            server_name,
            method,
            "rejecting unsupported Codex server request"
        );
        client.respond_error(&id, -32601, &format!("unsupported method: {method}"));
        let _ = ctx.event_tx.send(Ok(AgentEvent::ServerRequestRejected { method: method.to_owned(), server_name: server_name.to_owned() })).await;
        return;
    }
    if ctx.read_only {
        // The read-only sandbox answers on its own: read-only commands run,
        // anything else (file changes, extra permissions, writing or network
        // commands) is declined without asking.
        let client = client.clone();
        let method = method.to_owned();
        let params = params.clone();
        let cwd = params
            .get("cwd")
            .and_then(Value::as_str)
            .map(str::to_owned)
            .or_else(|| ctx.cwd.map(str::to_owned));
        tokio::spawn(async move {
            let response = tokio::task::spawn_blocking(move || read_only_verdict(&method, &params, cwd.as_deref()))
                .await
                .unwrap_or_else(|_| json!({ "decision": "decline" }));
            client.respond(&id, response);
        });
        return;
    }
    if auto_approve {
        client.respond(&id, json!({ "decision": "accept" }));
        return;
    }

    let changes = params
        .get("itemId")
        .and_then(Value::as_str)
        .and_then(|item| ctx.file_paths.get(item))
        .map(Vec::as_slice)
        .unwrap_or_default();
    let paths: Vec<String> = changes.iter().map(|c| c.path.clone()).collect();
    let from_subagent = params
        .get("threadId")
        .and_then(Value::as_str)
        .is_some_and(|thread| !thread.is_empty() && thread != ctx.root_thread);
    let mut question = approval_question(method, params, &paths, from_subagent);
    if question.permission.is_none() {
        let cwd = params.get("cwd").and_then(Value::as_str).or(ctx.cwd);
        question.permission = file_permission(method, params, changes, cwd);
    }
    let client = client.clone();
    let request_input = Arc::clone(request_input);
    let done = ctx.done.clone();
    let is_permissions = method == "item/permissions/requestApproval";
    let requested = params.get("permissions").cloned().unwrap_or(Value::Null);
    tokio::spawn(async move {
        let Some(verdict) = ask_yes_no(request_input, question, done).await else {
            return;
        };
        // Never silently allowed: a dropped resolver cancels, "No" declines.
        if is_permissions {
            // The granted profile mirrors the requested one; a refusal grants
            // nothing (scope "turn": never a durable session-wide grant).
            let granted = match verdict {
                Verdict::Accept => requested,
                Verdict::Decline | Verdict::Gone => json!({}),
            };
            client.respond(&id, json!({ "permissions": granted, "scope": "turn" }));
            return;
        }
        let decision = match verdict {
            Verdict::Accept => "accept",
            Verdict::Decline => "decline",
            Verdict::Gone => "cancel",
        };
        client.respond(&id, json!({ "decision": decision }));
    });
}

fn elicitation_response(verdict: Verdict) -> Value {
    json!({ "action": match verdict {
        Verdict::Accept => "accept",
        Verdict::Decline => "decline",
        Verdict::Gone => "cancel",
    } })
}

/// The MCP tool behind a Codex tool-call approval (`_meta.codex_approval_kind`
/// `"mcp_tool_call"`). Connector apps report under `codex_apps`, so their
/// connector name stands in for the server.
fn mcp_tool_call(params: &Value) -> Option<mast_proto::PermissionRequest> {
    let meta = params.get("_meta")?;
    if meta.get("codex_approval_kind")?.as_str()? != "mcp_tool_call" {
        return None;
    }
    let name = |v: Option<&Value>| {
        v.and_then(Value::as_str)
            .filter(|s| !s.is_empty() && !s.chars().any(char::is_control))
            .map(str::to_owned)
    };
    let server = if meta.get("source").and_then(Value::as_str) == Some("connector") {
        name(meta.get("connector_name")).or_else(|| name(meta.get("connector_id")))?
    } else {
        name(params.get("serverName"))?
    };
    Some(mast_proto::PermissionRequest::McpTool {
        server,
        tool: name(meta.get("tool_name"))?,
    })
}

fn elicitation_question(params: &Value) -> UserInputQuestion {
    let server = params
        .get("serverName")
        .and_then(Value::as_str)
        .unwrap_or("unknown server");
    let message = params
        .get("message")
        .and_then(Value::as_str)
        .unwrap_or("Approval requested");
    let url = params
        .get("url")
        .and_then(Value::as_str)
        .map(|url| format!("\nURL: {url}"))
        .unwrap_or_default();
    let schema = params
        .get("requestedSchema")
        .filter(|schema| !schema.is_null())
        .map(|schema| format!("\nRequested form: {schema}"))
        .unwrap_or_default();
    UserInputQuestion {
        permission: mcp_tool_call(params),
        command_approval: None,
        approval_scope: Some(mast_proto::ApprovalScope::Summary),
        allow_custom: false,
        id: new_message_id(),
        header: "MCP server request".into(),
        question: format!("{server}: {message}{url}{schema}"),
        options: vec!["Yes".into(), "No".into()],
        multi_select: false,
    }
}

/// Parse `item/tool/requestUserInput` questions into (wire id, question)
/// pairs, tolerant of field spellings; answers key by the WIRE id.
fn user_input_questions(params: &Value) -> Vec<(String, UserInputQuestion)> {
    params
        .get("questions")
        .and_then(Value::as_array)
        .map(|a| a.as_slice())
        .unwrap_or_default()
        .iter()
        .enumerate()
        .map(|(ix, q)| {
            let field = |keys: [&str; 3]| {
                keys.iter()
                    .find_map(|k| q.get(*k).and_then(Value::as_str))
                    .unwrap_or("")
                    .to_owned()
            };
            let wire_id = {
                let id = field(["id", "questionId", "question_id"]);
                if id.is_empty() { format!("q{ix}") } else { id }
            };
            let question = UserInputQuestion { permission: None,
                command_approval: None,
                approval_scope: None,
                allow_custom: false,
                id: new_message_id(),
                header: {
                    let h = field(["header", "title", "label"]);
                    if h.is_empty() {
                        "Codex question".into()
                    } else {
                        h
                    }
                },
                question: field(["question", "prompt", "text"]),
                options: q
                    .get("options")
                    .and_then(Value::as_array)
                    .map(|a| a.as_slice())
                    .unwrap_or_default()
                    .iter()
                    .map(|op| match op {
                        Value::String(s) => s.clone(),
                        other => other
                            .get("label")
                            .or_else(|| other.get("value"))
                            .and_then(Value::as_str)
                            .unwrap_or("")
                            .into(),
                    })
                    .collect(),
                multi_select: ["multiSelect", "multi_select"]
                    .iter()
                    .find_map(|k| q.get(*k).and_then(Value::as_bool))
                    .unwrap_or(false),
            };
            (wire_id, question)
        })
        .collect()
}

/// One path a `fileChange` touches and what it does there.
#[derive(Debug, Clone, PartialEq)]
struct FileChange {
    path: String,
    access: mast_proto::FileAccess,
}

/// The paths of a `fileChange` item's `changes` (empty when absent): `add`
/// writes a new file, `update` edits one (a move deletes the old path and
/// writes the new one), `delete` deletes; an unknown kind counts as a write.
fn file_changes(changes: Option<&Value>) -> Vec<FileChange> {
    use mast_proto::FileAccess;
    let mut out = Vec::new();
    for change in changes.and_then(Value::as_array).map(Vec::as_slice).unwrap_or_default() {
        let Some(path) = change.get("path").and_then(Value::as_str) else {
            continue;
        };
        let kind = change.get("kind");
        let kind_name = kind
            .and_then(|k| k.get("type").or(Some(k)))
            .and_then(Value::as_str)
            .unwrap_or("");
        let moved_to = kind
            .and_then(|k| k.get("move_path").or_else(|| k.get("movePath")))
            .and_then(Value::as_str)
            .filter(|p| !p.is_empty());
        let access = match (kind_name, moved_to) {
            ("update", None) => FileAccess::Edit,
            ("delete", _) | ("update", Some(_)) => FileAccess::Delete,
            _ => FileAccess::Write,
        };
        out.push(FileChange { path: path.to_owned(), access });
        if let Some(to) = moved_to {
            out.push(FileChange { path: to.to_owned(), access: FileAccess::Write });
        }
    }
    out
}

/// `path` made absolute (relative paths join `cwd`); `None` when relative
/// with no absolute cwd. `.` and `..` stay as they are: collapsing `a/link/..`
/// here would name a different file from the one the OS reaches when `link`
/// is a symlink, so the engine resolves them part by part on disk.
fn absolute_path(path: &str, cwd: Option<&str>) -> Option<std::path::PathBuf> {
    use std::path::{Path, PathBuf};
    if Path::new(path).is_absolute() {
        return Some(PathBuf::from(path));
    }
    Some(Path::new(cwd.filter(|c| Path::new(c).is_absolute())?).join(path))
}

/// The structured permission a file approval carries, so Mast rules and
/// suggestions treat it like Claude's Read/Edit/Write: a `fileChange`'s
/// paths, or a permissions request that only asks for plain filesystem
/// paths, each path with its own access (a profile that reads one path and
/// writes another is checked per path, so a `Read` deny still applies).
/// Paths are made absolute against `cwd`; the engine decides from canonical
/// paths whether they sit in the workspace. `None` when nothing is
/// structured (no paths, a glob or special path, a deny entry, network
/// access).
fn file_permission(
    method: &str,
    params: &Value,
    item_changes: &[FileChange],
    cwd: Option<&str>,
) -> Option<mast_proto::PermissionRequest> {
    use mast_proto::FileAccess;
    let entries: Vec<(String, FileAccess)> = if method.contains("fileChange") {
        let inline = file_changes(params.get("changes"));
        let changes = if inline.is_empty() { item_changes } else { inline.as_slice() };
        changes.iter().map(|c| (c.path.clone(), c.access)).collect()
    } else if method.contains("permissions") {
        permission_file_entries(params.get("permissions")?)?
    } else {
        return None;
    };
    let access = entries.iter().map(|(_, access)| *access).max()?;
    let mut resolved: Vec<(String, FileAccess)> = Vec::new();
    for (path, path_access) in &entries {
        let entry = (absolute_path(path, cwd)?.to_string_lossy().into_owned(), *path_access);
        if !resolved.contains(&entry) {
            resolved.push(entry);
        }
    }
    let path_access = if resolved.iter().all(|(_, a)| *a == access) {
        Vec::new()
    } else {
        resolved.iter().map(|(_, a)| *a).collect()
    };
    let paths = resolved.into_iter().map(|(p, _)| p).collect();
    Some(mast_proto::PermissionRequest::File { access, paths, path_access })
}

/// The structured permission Mast checks for a Codex approval request whose
/// paths are in its params (a permissions profile, or a file change with
/// inline `changes`), as the run builds it. Exposed so the engine's tests can
/// check what the provider hands over end to end.
pub fn approval_file_permission(method: &str, params: &Value, cwd: Option<&str>) -> Option<mast_proto::PermissionRequest> {
    file_permission(method, params, &[], cwd)
}

/// The plain paths an `item/permissions/requestApproval` profile asks for:
/// `fileSystem.read`/`write` arrays and `entries` of `access: read|write`
/// with `path: {type: "path"}`. `None` if it also asks for network access or
/// holds a glob, special path or deny entry.
fn permission_file_entries(permissions: &Value) -> Option<Vec<(String, mast_proto::FileAccess)>> {
    use mast_proto::FileAccess;
    let object = permissions.as_object()?;
    for (key, value) in object {
        match key.as_str() {
            "fileSystem" => {}
            "network" if value.is_null() => {}
            "network" if value.get("enabled").and_then(Value::as_bool) != Some(true)
                && value.as_object().is_some_and(|n| n.keys().all(|k| k == "enabled")) => {}
            _ => return None,
        }
    }
    let fs = object.get("fileSystem")?.as_object()?;
    let mut out = Vec::new();
    for (key, value) in fs {
        match key.as_str() {
            "read" | "write" => {
                let access = if key == "read" { FileAccess::Read } else { FileAccess::Write };
                for path in value.as_array().map(Vec::as_slice).unwrap_or_default() {
                    out.push((path.as_str()?.to_owned(), access));
                }
                if !value.is_null() && !value.is_array() {
                    return None;
                }
            }
            "entries" => {
                for entry in value.as_array().map(Vec::as_slice).unwrap_or_default() {
                    let access = match entry.get("access").and_then(Value::as_str)? {
                        "read" => FileAccess::Read,
                        "write" => FileAccess::Write,
                        _ => return None,
                    };
                    let path = entry.get("path")?;
                    if path.get("type").and_then(Value::as_str)? != "path" {
                        return None;
                    }
                    out.push((path.get("path")?.as_str()?.to_owned(), access));
                }
                if !value.is_null() && !value.is_array() {
                    return None;
                }
            }
            _ => return None,
        }
    }
    (!out.is_empty()).then_some(out)
}

/// The reply a read-only run gives an approval request without asking: a
/// command that passes [`crate::shell_commands::read_only_check`] is accepted,
/// any other command or file change is declined, and a permissions request is
/// granted nothing.
fn read_only_verdict(method: &str, params: &Value, cwd: Option<&str>) -> Value {
    if method.contains("permissions") {
        return json!({ "permissions": {}, "scope": "turn" });
    }
    if !method.contains("commandExecution") {
        return json!({ "decision": "decline" });
    }
    let Some(command) = params.get("command").filter(|c| c.is_string() || c.is_array()) else {
        return json!({ "decision": "decline" });
    };
    let allowed = crate::shell_commands::read_only_check(command, &mut || {
        cwd.is_some_and(|dir| !crate::shell_commands::git_config_runs_programs(std::path::Path::new(dir), &[]))
    });
    if let Err(reason) = &allowed {
        tracing::info!(target: "mast_harness::codex", reason = %reason, "read-only sandbox declined a command");
    }
    json!({ "decision": if allowed.is_ok() { "accept" } else { "decline" } })
}

/// Synthesize the yes/no question an approval request surfaces to the user.
/// `paths` are the affected files when the wire carries none of its own
/// (0.154.0 file-change approvals); `from_subagent` labels a child thread's.
fn approval_question(
    method: &str,
    params: &Value,
    paths: &[String],
    from_subagent: bool,
) -> UserInputQuestion {
    let reason = params
        .get("reason")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|r| !r.is_empty());
    use mast_proto::ApprovalScope::{Summary, Visible};
    let (header, mut question, approval_scope) = if method.contains("commandExecution") {
        let command = match params.get("command") {
            Some(Value::String(s)) => s.clone(),
            Some(Value::Array(parts)) => parts
                .iter()
                .filter_map(Value::as_str)
                .collect::<Vec<_>>()
                .join(" "),
            _ => String::new(),
        };
        (
            "Approve command".to_owned(),
            if command.is_empty() {
                "Codex wants to run a command. Allow it?".to_owned()
            } else {
                format!("Codex wants to run `{command}`. Allow it?")
            },
            if params.get("command").is_some_and(|command| match command {
                Value::String(command) => !command.trim().is_empty(),
                Value::Array(argv) => !argv.is_empty() && argv.iter().all(Value::is_string),
                _ => false,
            }) { Visible } else { Summary },
        )
    } else if method.contains("permissions") {
        let requested = params
            .get("permissions")
            .map(Value::to_string)
            .unwrap_or_default();
        let header = if params.get("permissions").is_some_and(Value::is_object) {
            "Approve permissions"
        } else {
            "Approve permissions (scope unavailable)"
        };
        (
            header.to_owned(),
            format!(
                "Codex requests additional permissions for this turn: {requested}. Allow them?"
            ),
            if params.get("permissions").is_some_and(Value::is_object) { Visible } else { Summary },
        )
    } else {
        // Older builds inline the changes; 0.154.0 leaves them on the item.
        let inline: Vec<&str> = params
            .get("changes")
            .and_then(Value::as_array)
            .map(|a| a.as_slice())
            .unwrap_or_default()
            .iter()
            .filter_map(|c| c.get("path").and_then(Value::as_str))
            .collect();
        let listed = if inline.is_empty() {
            paths.join(", ")
        } else {
            inline.join(", ")
        };
        let header = if listed.is_empty() {
            "Approve file change (scope unavailable)"
        } else {
            "Approve file change"
        };
        (
            header.to_owned(),
            if listed.is_empty() {
                "Codex wants to modify files. Allow it?".to_owned()
            } else {
                format!("Codex wants to modify {listed}. Allow it?")
            },
            if listed.is_empty() { Summary } else { Visible },
        )
    };
    if let Some(reason) = reason {
        question.push_str(&format!(" Reason: {reason}"));
    }
    if !method.contains("commandExecution")
        && let Some(cwd) = params.get("cwd").and_then(Value::as_str)
    {
        question.push_str(&format!(" Working directory: {cwd}"));
    }
    if method.contains("fileChange")
        && let Some(root) = params.get("grantRoot").and_then(Value::as_str)
    {
        question.push_str(&format!(" Requested root: {root}"));
    }
    UserInputQuestion {
        permission: method
            .contains("commandExecution")
            .then(|| params.get("command"))
            .flatten()
            .filter(|command| command.is_string() || command.is_array())
            .map(|command| mast_proto::PermissionRequest::Command {
                command: command.clone(),
            }),
        command_approval: if method.contains("commandExecution") {
            params.get("command")
                .filter(|command| command.is_string() || command.is_array())
                .map(|command| mast_proto::CommandApproval {
                    command: command.clone(),
                    cwd: params.get("cwd").and_then(Value::as_str).map(str::to_owned),
                    reason: reason.map(str::to_owned),
                    sandbox_permissions: params.get("sandboxPermissions").cloned(),
                })
        } else {
            None
        },
        approval_scope: Some(approval_scope),
        allow_custom: false,
        id: new_message_id(),
        header: if from_subagent {
            format!("{header} (subagent)")
        } else {
            header
        },
        question,
        options: vec!["Yes".into(), "No".into()],
        multi_select: false,
    }
}

use crate::{Signal, send_signal, shutdown_child};

#[cfg(test)]
mod tests {
    #[test]
    fn a_credits_error_is_tagged_account_wide_and_other_errors_are_not() {
        let tag = |message: &str, code: Option<&str>| {
            let mut event = AgentEvent::Error { message: message.into(), code: code.map(str::to_owned), resets_at: None };
            classify_usage_limit(&mut event);
            match event { AgentEvent::Error { code, .. } => code, _ => unreachable!() }
        };
        assert_eq!(tag("Your workspace is out of credits. Add credits to continue.", None).as_deref(), Some("usage_limit"));
        assert_eq!(tag("You've hit your usage limit. Try again later.", None).as_deref(), Some("usage_limit"));
        assert_eq!(tag("Steering failed: broken pipe", None), None);
        assert_eq!(tag("Read the usage limit docs", None), None);
        assert_eq!(tag("out of credits", Some("other")).as_deref(), Some("other"));
    }

    use super::*;
    use serde_json::json;
    use mast_proto::PermissionRequest;

    #[test]
    fn permission_requests_come_from_structured_fields_only() {
        let notion = json!({"serverName":"notion", "mode":"form", "message":"Allow?",
            "_meta":{"codex_approval_kind":"mcp_tool_call", "tool_name":"notion-update-page", "tool_params":{"page_id":"x"}}});
        assert_eq!(
            elicitation_question(&notion).permission,
            Some(PermissionRequest::McpTool { server: "notion".into(), tool: "notion-update-page".into() })
        );
        let connector = json!({"serverName":"codex_apps", "_meta":{"codex_approval_kind":"mcp_tool_call",
            "tool_name":"search", "source":"connector", "connector_id":"c1", "connector_name":"Linear"}});
        assert_eq!(
            elicitation_question(&connector).permission,
            Some(PermissionRequest::McpTool { server: "Linear".into(), tool: "search".into() })
        );
        for other in [
            json!({"serverName":"notion", "message":"Pick one"}),
            json!({"serverName":"notion", "_meta":{"codex_approval_kind":"browser_auth", "tool_name":"x"}}),
            json!({"serverName":"notion", "_meta":{"codex_approval_kind":"mcp_tool_call"}}),
        ] {
            assert_eq!(elicitation_question(&other).permission, None, "{other}");
        }
        let command = approval_question(
            "item/commandExecution/requestApproval",
            &json!({"command":"/bin/zsh -lc 'gh_read pulls'", "cwd":"/tmp"}), &[], false,
        );
        assert_eq!(command.permission, Some(PermissionRequest::Command { command: json!("/bin/zsh -lc 'gh_read pulls'") }));
        let network_only = approval_question(
            "item/commandExecution/requestApproval",
            &json!({"command":null, "networkApprovalContext":{"host":"x", "protocol":"https"}}), &[], false,
        );
        assert_eq!(network_only.permission, None);
        let file = approval_question("item/fileChange/requestApproval", &json!({"changes":[]}), &[], false);
        assert_eq!(file.permission, None);
    }

    fn instruction_request(
        resume: Option<&str>,
        transition: mast_proto::InstructionTransition,
    ) -> RunRequest {
        let mut request: RunRequest = serde_json::from_value(json!({
            "prompt": "p", "model": "gpt-5.6-luna", "reasoning": null, "cwd": "/w",
            "sandbox": "workspace-write", "resume": resume
        }))
        .unwrap();
        request.instructions = Some(mast_proto::InstructionDelivery {
            envelope: mast_proto::InstructionEnvelope {
                revision_id: "rev-1".into(),
                revision_hash: "hash-1".into(),
                envelope_version: 1,
                envelope_sha256: mast_proto::envelope_sha256("ENVELOPE-1\n"),
                rendered: "ENVELOPE-1\n".into(),
            },
            transition,
        });
        request
    }

    #[test]
    fn context_window_is_passed_to_start_and_resume_without_changing_defaults() {
        let mut request = instruction_request(None, mast_proto::InstructionTransition::Fresh);
        assert!(!thread_start_params(&request, false).contains_key("config"));
        request.model_options.insert("contextWindow".into(), json!("872000"));
        let mut start = thread_start_params(&request, false);
        assert_eq!(start["config"]["model_context_window"], json!(872000));
        let tools = crate::AgentToolsInjection {
            claude_worker_setting_sources: None,
            tool_policy: None,
            autonomous_leaf: false,
            keep_user_mast_servers: true,
            server_name: "mast-agent".into(), command: "/opt/mast".into(),
            args: vec!["mcp".into()], env: Default::default(),
        };
        with_agent_tools(&mut start, Some(&tools));
        assert_eq!(start["config"]["model_context_window"], json!(872000));
        assert_eq!(start["config"]["mcp_servers.mast-agent.command"], json!("/opt/mast"));
        let resumed = thread_resume_params(&start, "thread");
        assert_eq!(resumed["config"]["model_context_window"], json!(872000));
        assert!(thread_start_params(&request, true)["config"].get("model_context_window").is_none());
        for value in ["default", "0", "-1", "invalid"] {
            request.model_options.insert("contextWindow".into(), json!(value));
            assert!(!thread_start_params(&request, false).contains_key("config"));
        }
    }

    #[test]
    fn user_mast_servers_are_disabled_for_the_thread_unless_kept() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(
            dir.path().join("config.toml"),
            "[mcp_servers.mast-desktop]\ncommand = \"/home/u/.local/bin/mast\"\nargs = [\"mcp\", \"--peer\", \"desktop\"]\n\
             [mcp_servers.figma]\ncommand = \"figma-mcp\"\n",
        )
        .unwrap();
        let mut tools = crate::AgentToolsInjection {
            claude_worker_setting_sources: None,
            tool_policy: None,
            autonomous_leaf: false,
            keep_user_mast_servers: false,
            server_name: "mast-agent".into(), command: "/opt/mast".into(),
            args: vec!["mcp".into()], env: Default::default(),
        };
        let request = instruction_request(None, mast_proto::InstructionTransition::Fresh);
        let mut start = thread_start_params(&request, false);
        with_agent_tools(&mut start, Some(&tools));
        without_user_mast_servers(&mut start, Some(&tools), Some(dir.path()));
        let config = start["config"].as_object().unwrap();
        assert_eq!(config["mcp_servers.mast-desktop.enabled"], json!(false));
        assert_eq!(config["mcp_servers.mast-agent.enabled"], json!(true));
        assert!(!config.keys().any(|key| key.starts_with("mcp_servers.figma")), "{config:?}");
        let resumed = thread_resume_params(&start, "thread");
        assert_eq!(resumed["config"]["mcp_servers.mast-desktop.enabled"], json!(false));

        tools.keep_user_mast_servers = true;
        let mut kept = thread_start_params(&request, false);
        without_user_mast_servers(&mut kept, Some(&tools), Some(dir.path()));
        assert!(!kept.contains_key("config"));
        let mut no_tools = thread_start_params(&request, false);
        without_user_mast_servers(&mut no_tools, None, Some(dir.path()));
        assert!(!no_tools.contains_key("config"));
    }

    #[test]
    fn autonomous_runs_compact_early_inside_the_selected_window() {
        let mut request = instruction_request(None, mast_proto::InstructionTransition::Fresh);
        let mut tools = crate::AgentToolsInjection {
            claude_worker_setting_sources: None,
            tool_policy: None,
            autonomous_leaf: true,
            keep_user_mast_servers: true,
            server_name: "mast-agent".into(), command: "/opt/mast".into(),
            args: vec!["mcp".into()], env: Default::default(),
        };
        let mut start = thread_start_params(&request, false);
        with_autocompact(&mut start, &request, Some(&tools), None);
        assert!(!start.contains_key("config"), "no selected window and no model info keeps the default");
        request.model_options.insert("contextWindow".into(), json!("200000"));
        let mut start = thread_start_params(&request, false);
        with_autocompact(&mut start, &request, Some(&tools), None);
        assert_eq!(start["config"]["model_auto_compact_token_limit"], json!(170000));
        assert_eq!(start["config"]["model_context_window"], json!(200000));
        assert_eq!(thread_resume_params(&start, "t")["config"]["model_auto_compact_token_limit"], json!(170000));
        // No selection: the model's own default window from the CLI cache.
        let home = tempfile::tempdir().unwrap();
        std::fs::write(
            home.path().join("models_cache.json"),
            r#"{"models":[{"slug":"m1","context_window":272000,"max_context_window":272000}]}"#,
        )
        .unwrap();
        let mut unselected = instruction_request(None, mast_proto::InstructionTransition::Fresh);
        unselected.model = Some("m1".into());
        let mut start = thread_start_params(&unselected, false);
        with_autocompact(&mut start, &unselected, Some(&tools), Some(home.path()));
        assert_eq!(start["config"]["model_auto_compact_token_limit"], json!(231200));
        tools.autonomous_leaf = false;
        let mut start = thread_start_params(&request, false);
        with_autocompact(&mut start, &request, Some(&tools), None);
        assert!(start["config"].get("model_auto_compact_token_limit").is_none());
    }

    #[test]
    fn developer_instructions_ride_thread_start_and_every_resume() {
        use mast_proto::InstructionTransition::{Continue, Fresh};
        let fresh = thread_start_params(&instruction_request(None, Fresh), false);
        assert_eq!(fresh["developerInstructions"], json!("ENVELOPE-1\n"));
        assert!(fresh.get("baseInstructions").is_none());
        // Native resume / crash respawn: the identical applied revision is
        // re-supplied on thread/resume (guards the latent swap at compaction).
        let resumed = thread_resume_params(
            &thread_start_params(&instruction_request(Some("th-1"), Continue), false),
            "th-1",
        );
        assert_eq!(resumed["threadId"], json!("th-1"));
        assert_eq!(resumed["developerInstructions"], json!("ENVELOPE-1\n"));
    }

    /// A Codex CLI stand-in that only answers the instruction probe.
    #[cfg(unix)]
    fn probe_only_codex(dir: &std::path::Path) -> std::path::PathBuf {
        use std::os::unix::fs::PermissionsExt;
        let exe = dir.join("codex");
        std::fs::write(&exe, "#!/bin/sh\necho codex-cli 0.154.0\n").unwrap();
        std::fs::set_permissions(&exe, std::fs::Permissions::from_mode(0o755)).unwrap();
        exe
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn a_named_agent_rides_developer_instructions_ahead_of_the_envelope() {
        use mast_proto::InstructionTransition::Fresh;
        let root = tempfile::tempdir().unwrap();
        let repo = root.path().join("repo");
        let account = root.path().join("account");
        std::fs::create_dir_all(repo.join(".git")).unwrap();
        std::fs::create_dir_all(account.join("agents")).unwrap();
        std::fs::write(
            account.join("agents").join("pr-review.toml"),
            "name = \"pr-review\"\ndescription = \"Reviews\"\nmodel = \"ignored\"\n\
             developer_instructions = \"Review carefully.\"\n",
        )
        .unwrap();
        let harness = CodexHarness::new()
            .with_executable(probe_only_codex(root.path()))
            .with_account_home(&account);
        let mut request = instruction_request(None, Fresh);
        request.cwd = repo.join("src").to_string_lossy().into_owned();
        assert_eq!(harness.agent_instructions(&request).await.unwrap(), None);

        request
            .model_options
            .insert(mast_proto::AGENT_OPTION.into(), json!("pr-review"));
        let text = harness.agent_instructions(&request).await.unwrap().unwrap();
        assert_eq!(text, "Review carefully.\n\nENVELOPE-1\n");
        let mut start = thread_start_params(&request, false);
        with_agent_instructions(&mut start, Some(&text));
        assert_eq!(start["developerInstructions"], json!(text));
        assert!(start.get("model").is_some_and(|m| m == "gpt-5.6-luna"));
        assert_eq!(
            thread_resume_params(&start, "th-1")["developerInstructions"],
            json!(text)
        );

        // The agent alone, without Work Outline instructions.
        request.instructions = None;
        assert_eq!(
            harness.agent_instructions(&request).await.unwrap().as_deref(),
            Some("Review carefully.\n")
        );

        // A project definition wins over the user's.
        let project = crate::agent_definition::claude_definition_path(&repo, "pr-review");
        std::fs::create_dir_all(project.parent().unwrap()).unwrap();
        std::fs::write(&project, "---\nname: pr-review\n---\nProject review.\n").unwrap();
        assert_eq!(
            harness.agent_instructions(&request).await.unwrap().as_deref(),
            Some("Project review.\n")
        );

        request
            .model_options
            .insert(mast_proto::AGENT_OPTION.into(), json!("missing"));
        let error = harness.agent_instructions(&request).await.unwrap_err();
        assert!(matches!(error, HarnessError::Agent { .. }), "{error}");
        assert!(error.to_string().contains("missing.toml"), "{error}");
    }

    /// The Mast MCP server rides the thread `config` layer on thread/start
    /// AND on every thread/resume (the resume params clone the start params).
    #[test]
    fn agent_tools_ride_thread_start_and_resume_config() {
        let tools = crate::AgentToolsInjection {
            claude_worker_setting_sources: None,
            tool_policy: None,
            autonomous_leaf: false,
            keep_user_mast_servers: true,
            server_name: "mast-agent".into(),
            command: std::path::PathBuf::from("/opt/mast/bin/mast"),
            args: vec!["mcp".into()],
            env: std::collections::BTreeMap::from([("MAST_AGENT_TOKEN".into(), "tok".into())]),
        };
        let mut request = instruction_request(None, mast_proto::InstructionTransition::Fresh);
        request.instructions = None;
        let mut start = thread_start_params(&request, false);
        with_agent_tools(&mut start, None);
        assert!(start.get("config").is_none());
        with_agent_tools(&mut start, Some(&tools));
        assert_eq!(
            start["config"]["mcp_servers.mast-agent.command"],
            json!("/opt/mast/bin/mast")
        );
        let resumed = thread_resume_params(&start, "th-1");
        assert_eq!(
            resumed["config"]["mcp_servers.mast-agent.env"]["MAST_AGENT_TOKEN"],
            json!("tok")
        );
    }

    #[test]
    fn runs_without_instructions_send_no_developer_instructions() {
        let mut request = instruction_request(None, mast_proto::InstructionTransition::Fresh);
        request.instructions = None;
        assert!(
            thread_start_params(&request, false)
                .get("developerInstructions")
                .is_none()
        );
    }

    #[test]
    fn read_only_auto_approve_stays_read_only_and_never_asks() {
        let mut request = instruction_request(None, mast_proto::InstructionTransition::Fresh);
        request.instructions = None;
        request.sandbox = mast_proto::SandboxLevel::ReadOnly;
        request.auto_approve = true;
        request.sandbox = effective_sandbox(&request, false);
        assert_eq!(request.sandbox, mast_proto::SandboxLevel::ReadOnly);
        let params = thread_start_params(&request, false);
        assert_eq!(params["approvalPolicy"], json!("never"));
        assert_eq!(params["sandbox"], json!(sandbox_mode(mast_proto::SandboxLevel::ReadOnly)));
        // Auto-approve still widens a writable run.
        request.sandbox = mast_proto::SandboxLevel::WorkspaceWrite;
        assert_eq!(effective_sandbox(&request, false), mast_proto::SandboxLevel::DangerFullAccess);
    }

    #[test]
    fn a_manager_run_gets_the_read_only_sandbox_even_when_auto() {
        for sandbox in [
            mast_proto::SandboxLevel::WorkspaceWrite,
            mast_proto::SandboxLevel::DangerFullAccess,
        ] {
            let mut request = instruction_request(None, mast_proto::InstructionTransition::Fresh);
            request.sandbox = sandbox;
            request.auto_approve = true;
            request.restrict_to_read_only();
            request.sandbox = effective_sandbox(&request, false);
            assert_eq!(request.sandbox, mast_proto::SandboxLevel::ReadOnly);
            let params = thread_start_params(&request, false);
            assert_eq!(
                params["sandbox"],
                json!(sandbox_mode(mast_proto::SandboxLevel::ReadOnly))
            );
        }
    }

    #[test]
    fn title_runs_keep_title_instructions_only() {
        let request = instruction_request(None, mast_proto::InstructionTransition::Fresh);
        let params = thread_start_params(&request, true);
        assert_eq!(
            params["developerInstructions"],
            json!(crate::TITLE_INSTRUCTIONS)
        );
    }

    #[test]
    fn a_revision_change_in_an_existing_thread_is_refused() {
        let replace = mast_proto::InstructionTransition::Replace {
            previous_revision_id: "rev-0".into(),
        };
        assert!(matches!(
            instructions::check_transition(&instruction_request(Some("th-1"), replace.clone())),
            Err(HarnessError::Capability { .. })
        ));
        // A fresh thread may carry any revision.
        assert!(instructions::check_transition(&instruction_request(None, replace)).is_ok());
        assert!(
            instructions::check_transition(&instruction_request(
                Some("th-1"),
                mast_proto::InstructionTransition::Continue
            ))
            .is_ok()
        );
    }

    #[test]
    fn current_schema_and_legacy_visibility_are_compatible() {
        let page = json!({"data":[{"model":"current", "hidden":false, "isDefault":true,
            "description":"Current model", "upgrade":"next", "upgradeInfo":{"retirementAt":"2026-12-01"},
            "availabilityNux":{"message":"Available"}, "serviceTiers":["default","fast"],
            "defaultServiceTier":"default", "inputModalities":["text","image"]}], "nextCursor":"next-page"});
        let (models, next) = parse_model_list_page(&page);
        assert_eq!(
            models[0].0.description.as_deref(),
            Some("Current model (upgrade: next)")
        );
        assert!(models[0].1);
        assert_eq!(next.as_deref(), Some("next-page"));
        assert!(!legacy_model_page(&page));
        assert!(legacy_model_page(&json!({"data":[{"model":"old"}]})));
        assert!(!legacy_model_page(&json!({"data":[]})));
    }

    #[test]
    fn elicitation_responses_and_question() {
        assert_eq!(
            elicitation_response(Verdict::Accept),
            json!({"action":"accept"})
        );
        assert_eq!(
            elicitation_response(Verdict::Decline),
            json!({"action":"decline"})
        );
        assert_eq!(
            elicitation_response(Verdict::Gone),
            json!({"action":"cancel"})
        );
        let question = elicitation_question(
            &json!({"serverName":"other", "message":"Allow?", "url":"https://example.com"}),
        );
        assert!(question.question.contains("other: Allow?"));
        assert!(question.question.contains("https://example.com"));
        assert_eq!(question.options, vec!["Yes", "No"]);
    }

    #[test]
    fn file_changes_carry_a_structured_permission() {
        use mast_proto::FileAccess;
        let changes = json!([
            {"path": "src/a.rs", "kind": {"type": "update"}},
            {"path": "/w/new.rs", "kind": {"type": "add"}},
        ]);
        let entries = file_changes(Some(&changes));
        assert_eq!(entries[0], FileChange { path: "src/a.rs".into(), access: FileAccess::Edit });
        assert_eq!(entries[1].access, FileAccess::Write);
        // A move deletes its source and writes its target; deletes delete;
        // an unknown kind writes.
        let moved = file_changes(Some(&json!([
            {"path": "/w/a", "kind": {"type": "update", "move_path": "/w/b"}},
            {"path": "/w/c", "kind": {"type": "delete"}},
            {"path": "/w/d", "kind": "weird"},
        ])));
        let access: Vec<_> = moved.iter().map(|c| (c.path.as_str(), c.access)).collect();
        assert_eq!(
            access,
            [("/w/a", FileAccess::Delete), ("/w/b", FileAccess::Write), ("/w/c", FileAccess::Delete), ("/w/d", FileAccess::Write)],
        );

        // Each path keeps its own access (the strongest heads the request);
        // relative paths resolve against the request cwd.
        let item = file_changes(Some(&changes));
        let permission = file_permission("item/fileChange/requestApproval", &json!({"itemId": "f1"}), &item, Some("/w"));
        assert_eq!(
            permission,
            Some(PermissionRequest::File {
                access: FileAccess::Write,
                paths: vec!["/w/src/a.rs".into(), "/w/new.rs".into()],
                path_access: vec![FileAccess::Edit, FileAccess::Write],
            }),
        );
        let edit_only = [FileChange { path: "../other/x.rs".into(), access: FileAccess::Edit }];
        assert_eq!(
            file_permission("item/fileChange/requestApproval", &json!({}), &edit_only, Some("/w/sub")),
            Some(PermissionRequest::File {
                access: FileAccess::Edit,
                paths: vec!["/w/sub/../other/x.rs".into()],
                path_access: vec![],
            }),
        );
        // Inline changes (older builds) win over the item's; a relative path
        // with no cwd, or no paths at all, has no structured permission.
        let inline = json!({"changes": [{"path": "/w/z", "kind": {"type": "delete"}}]});
        assert!(matches!(
            file_permission("item/fileChange/requestApproval", &inline, &item, None),
            Some(PermissionRequest::File { access: FileAccess::Delete, .. }),
        ));
        assert_eq!(file_permission("item/fileChange/requestApproval", &json!({}), &item, None), None);
        assert_eq!(file_permission("item/fileChange/requestApproval", &json!({}), &[], Some("/w")), None);
        // `..` reaches the engine intact, which resolves it on disk.
        assert_eq!(absolute_path("/a/../..", None), Some("/a/../..".into()));
        assert_eq!(absolute_path("link/../x", Some("/w")), Some("/w/link/../x".into()));
        assert_eq!(absolute_path("x", Some("rel")), None);
    }

    #[test]
    fn filesystem_permission_requests_become_file_permissions() {
        use mast_proto::FileAccess;
        let ask = |permissions: Value| {
            file_permission(
                "item/permissions/requestApproval",
                &json!({"permissions": permissions}),
                &[],
                Some("/w"),
            )
        };
        assert_eq!(
            ask(json!({"fileSystem": {"read": ["/w/docs", "/etc/hosts"], "write": null}, "network": null})),
            Some(PermissionRequest::File {
                access: FileAccess::Read,
                paths: vec!["/w/docs".into(), "/etc/hosts".into()],
                path_access: vec![],
            }),
        );
        assert_eq!(
            ask(json!({"fileSystem": {"entries": [
                {"access": "read", "path": {"type": "path", "path": "/w/a"}},
                {"access": "write", "path": {"type": "path", "path": "/w/b"}},
            ]}, "network": {"enabled": false}})),
            Some(PermissionRequest::File {
                access: FileAccess::Write,
                paths: vec!["/w/a".into(), "/w/b".into()],
                path_access: vec![FileAccess::Read, FileAccess::Write],
            }),
        );
        // The same path read and written keeps both entries, so a Read rule
        // and a Write rule are each checked.
        assert_eq!(
            ask(json!({"fileSystem": {"read": ["/w/a"], "write": ["/w/a"]}})),
            Some(PermissionRequest::File {
                access: FileAccess::Write,
                paths: vec!["/w/a".into(), "/w/a".into()],
                path_access: vec![FileAccess::Read, FileAccess::Write],
            }),
        );
        // Network, globs, special paths and deny entries stay unstructured.
        for unstructured in [
            json!({"network": {"enabled": true}}),
            json!({"fileSystem": {"read": ["/w"]}, "network": {"enabled": true}}),
            json!({"fileSystem": {"entries": [{"access": "read", "path": {"type": "glob_pattern", "pattern": "**"}}]}}),
            json!({"fileSystem": {"entries": [{"access": "read", "path": {"type": "special", "value": "root"}}]}}),
            json!({"fileSystem": {"entries": [{"access": "deny", "path": {"type": "path", "path": "/w"}}]}}),
            json!({"fileSystem": {"read": []}}),
            json!(null),
        ] {
            assert_eq!(ask(unstructured.clone()), None, "{unstructured}");
        }
    }

    #[test]
    fn read_only_runs_answer_approvals_without_asking() {
        let command = |command: Value| {
            read_only_verdict("item/commandExecution/requestApproval", &json!({"command": command}), None)
        };
        let accept = json!({"decision": "accept"});
        let decline = json!({"decision": "decline"});
        assert_eq!(command(json!("ls -la | head -5")), accept);
        assert_eq!(command(json!(["/bin/zsh", "-lc", "rg -n foo src && wc -l x"])), accept);
        assert_eq!(command(json!("ps aux | grep codex")), accept);
        assert_eq!(command(json!("rm -rf x")), decline);
        assert_eq!(command(json!("ls > out")), decline);
        assert_eq!(command(json!("curl https://x")), decline);
        // git needs a checked cwd.
        assert_eq!(command(json!("git status")), decline);
        assert_eq!(command(json!(7)), decline);
        assert_eq!(read_only_verdict("item/fileChange/requestApproval", &json!({}), None), decline);
        assert_eq!(
            read_only_verdict("item/permissions/requestApproval", &json!({"permissions": {"network": {"enabled": true}}}), None),
            json!({"permissions": {}, "scope": "turn"}),
        );
    }

    #[test]
    fn approval_questions_are_yes_no() {
        let q = approval_question(
            "item/commandExecution/requestApproval",
            &json!({"itemId": "c1", "command": "rm -rf /tmp/x"}),
            &[],
            false,
        );
        assert_eq!(q.header, "Approve command");
        assert!(q.question.contains("rm -rf /tmp/x"));
        assert_eq!(q.options, vec!["Yes".to_string(), "No".to_string()]);
        assert!(!q.multi_select);

        let q = approval_question(
            "item/fileChange/requestApproval",
            &json!({"changes": [{"path": "/a.rs"}, {"path": "/b.rs"}]}),
            &[],
            false,
        );
        assert_eq!(q.header, "Approve file change");
        assert!(q.question.contains("/a.rs, /b.rs"));

        // 0.154.0 carries no changes on the request: paths come from the item.
        let q = approval_question(
            "item/fileChange/requestApproval",
            &json!({"itemId": "f1", "reason": "needs write access"}),
            &["/w/hello.txt".to_string()],
            true,
        );
        assert_eq!(q.header, "Approve file change (subagent)");
        assert!(q.question.contains("/w/hello.txt"));
        assert!(q.question.ends_with("Reason: needs write access"));

        let q = approval_question("item/fileChange/requestApproval", &json!({"itemId": "f1"}), &[], false);
        assert_eq!(q.header, "Approve file change (scope unavailable)");
        let q = approval_question("item/permissions/requestApproval", &json!({}), &[], false);
        assert_eq!(q.header, "Approve permissions (scope unavailable)");

        // Command as argv array joins with spaces.
        let q = approval_question(
            "item/commandExecution/requestApproval",
            &json!({"command": ["git", "push", "--force"]}),
            &[],
            false,
        );
        assert!(q.question.contains("git push --force"));
        assert_eq!(q.command_approval.unwrap().command, json!(["git", "push", "--force"]));

        let q = approval_question(
            "item/commandExecution/requestApproval",
            &json!({"command": ["cargo", "test"], "cwd": "/w", "reason": "sandbox", "sandboxPermissions": "require_escalated"}),
            &[], false,
        );
        let details = q.command_approval.unwrap();
        assert_eq!(details.cwd.as_deref(), Some("/w"));
        assert_eq!(details.reason.as_deref(), Some("sandbox"));
        assert_eq!(details.sandbox_permissions, Some(json!("require_escalated")));
    }

    #[test]
    fn approval_policy_is_never_only_for_yolo_and_title_runs() {
        assert_eq!(approval_policy_for(true, false), "never");
        assert_eq!(approval_policy_for(false, true), "never");
        assert_eq!(approval_policy_for(false, false), "on-request");
    }

    #[test]
    fn model_page_skips_hidden_and_unknown_efforts() {
        let page = json!({
            "data": [
                {
                    "id": "hidden",
                    "model": "hidden",
                    "displayName": "Hidden",
                    "hidden": true,
                    "supportedReasoningEfforts": [{ "reasoningEffort": "high" }]
                },
                {
                    "id": "gpt-6-astra",
                    "model": "gpt-6-astra",
                    "displayName": "GPT-6-Astra",
                    "description": "  Most capable  ",
                    "hidden": false,
                    "supportedReasoningEfforts": [
                        { "reasoningEffort": "high" },
                        { "reasoningEffort": "future" }
                    ],
                    "serviceTiers": [{ "id": "priority", "name": "Fast" }],
                    "additionalSpeedTiers": ["fast"],
                    "defaultServiceTier": null,
                    "isDefault": true
                }
            ],
            "nextCursor": "next"
        });
        let (models, cursor) = parse_model_list_page(&page);
        assert_eq!(cursor.as_deref(), Some("next"));
        assert_eq!(models.len(), 1);
        let (astra, is_default) = &models[0];
        assert_eq!(astra.id, "gpt-6-astra");
        assert_eq!(astra.description.as_deref(), Some("Most capable"));
        assert_eq!(astra.reasoning_levels, vec![ReasoningLevel::High]);
        assert!(*is_default);
        assert_eq!(astra.options[0].choices.len(), 2);
        assert_eq!(astra.options[0].choices[1].id, "fast");
    }

    #[test]
    fn turn_router_never_revives_completed_turns() {
        let mut r = TurnRouter::default();
        r.note_completed("t-1");
        // The turn/start response arriving after turn/completed must not
        // resurrect the turn.
        r.adopt_started("t-1".into());
        assert_eq!(r.active, None);
        // Nor may a late turn/started notification.
        r.note_started("t-1".into());
        assert_eq!(r.active, None);

        r.note_started("t-2".into());
        assert_eq!(r.active.as_deref(), Some("t-2"));
        // A replacement started turn retires the stale one.
        r.note_started("t-3".into());
        assert_eq!(r.active.as_deref(), Some("t-3"));
        assert!(r.is_completed("t-2"));
    }
}
