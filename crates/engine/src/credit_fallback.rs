//! Credit fallback: a worker that runs out of credits or hits a usage limit
//! keeps going instead of sitting errored.
//!
//! A worker's usage limit is answered in this order:
//!
//! 1. another login of the same harness that has quota left (a signed-in
//!    managed account, or the Default login): a successor worker pinned to it;
//! 2. for a per-model Claude limit only, one model down in place (Opus to
//!    Sonnet to Haiku, never up) and the failed turn again, unless the account
//!    is known to have nothing left for that model;
//! 3. a successor on another enabled harness, the one with the most quota
//!    left. With no harness left it reports instead.
//!
//! Quota comes from [`Headroom`]. Until something supplies it everything is
//! unknown, so step 1 never applies and step 3 takes Claude first, then the
//! other harnesses in order. A successor is a new chat on the same work item;
//! the stalled chat is kept, and its worktree is saved as a task checkpoint
//! (see [`crate::task_checkpoint`]) before the successor starts. Cursor's
//! transient `rate_limit` is never acted on.
//!
//! The record is a set of keys in the durable processed-command ledger, keyed
//! by (chat, error entry id): `decided` holds the decision itself, so a retry,
//! a manual Retry or a restart re-reads it instead of deciding again,
//! `checkpoint` holds the saved commit so the successor's prompt never changes
//! between attempts, and `switched`, `created`, `requeued`, `reported` and `done` mark the steps. A
//! chat that was already errored when the host started is only resumed if it
//! has a decision; it never gets a new one.
//!
//! A project Manager has no parent and follows its role's `fallback_chain`
//! instead. The first usable entry after the one the chat is on becomes a
//! hand-off intent that the automatic Manager hand-off loop completes, so the
//! role rotation, wake transfer and restart recovery are that path's. An empty
//! chain leaves the Manager errored as before. A chain with no usable entry
//! left says so in the Manager chat and raises one Required Action. The
//! assistant's chain is ignored.
//!
//! Which limits are per model, from the vendors' docs (checked 2026-11-23):
//! only Claude has any. Its `seven_day_opus` / `seven_day_sonnet` windows and
//! the "You've hit your Opus limit" message apply only to requests to that
//! family, so switching models keeps the chat working; the session (5-hour)
//! and all-model weekly windows are shared by every Claude model. Codex limits
//! (5-hour and weekly, or credits) are one pool per account that Codex and
//! ChatGPT share, and OpenAI states that switching models does not restore
//! it. Cursor's included usage is one weekly pool per account (a legacy plan
//! has two monthly pools, Cursor models and third-party models), so a
//! `usage_limit` there is treated as account-wide too: the answer is another
//! harness, never another Cursor model. A Claude limit of any other family
//! (for instance a separate Fable weekly window) classifies as account-wide
//! `usage_weekly` and so moves to another harness rather than another Claude
//! model, which is safe but conservative.

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::Arc;

use mast_proto::work_outline::{WorkOutlineErrorCode, derive_id, roles};
use mast_proto::{
    ChatDiffTargetSource, CreateChatForWorkItemParams, HarnessId, SessionStatus, StandingRole, StandingRoleKind,
    StandingRoleModel, WorkItemPrompt, cheaper_claude_model,
};
use tokio_util::sync::CancellationToken;

use crate::artifacts::ArtifactsService;
use crate::automatic_manager_handoff::{manager_status, no_status_text};
use crate::handoff_roles::{AutomaticHandoff, RoleObservations};
use crate::managed_accounts::supports_managed_accounts;
use crate::orchestrator_wakes::OrchestratorWakes;
use crate::sessions::SessionsEngine;
use crate::task_checkpoint::{self, CheckpointRequest};
use crate::work_outline::LEDGER_KEY_PREFIX;
use crate::work_outline_launch::WorkItemLaunchService;
use crate::{DocHost, WorkspaceHost};

/// Give up on one chat's step after this many one-second attempts. The
/// decision stays recorded, so the next start resumes it.
const MAX_ATTEMPTS: u32 = 60;

#[derive(Debug, Clone, PartialEq, Eq)]
enum Decision {
    /// Move the chat down to `to`, the next cheaper model, and re-run.
    Step { to: String },
    /// Start a successor worker on `harness`.
    Successor(HarnessId),
    /// Start a successor worker on `harness` pinned to a chosen account; an
    /// empty `account` is the Default login.
    Switch { harness: HarnessId, account: String },
    /// Nothing to switch to: report only.
    Report,
    /// A Manager's hand-off to entry `index` of its fallback chain. The
    /// harness and model are stored so a replay never reads the chain again.
    Chain { index: usize, harness: HarnessId, model: Option<String> },
    /// A Manager's chain has no usable entry left.
    Exhausted,
}

impl Decision {
    fn encode(&self) -> String {
        match self {
            Self::Step { to } => format!("step:{to}"),
            Self::Successor(harness) => format!("successor:{}", harness_name(*harness)),
            Self::Switch { harness, account } => format!("switch:{}:{account}", harness_name(*harness)),
            Self::Report => "report".into(),
            Self::Chain { index, harness, model } => {
                format!("chain:{index}:{}:{}", harness_name(*harness), model.as_deref().unwrap_or_default())
            }
            Self::Exhausted => "exhausted".into(),
        }
    }

    fn decode(text: &str) -> Option<Self> {
        if text == "report" {
            return Some(Self::Report);
        }
        if text == "exhausted" {
            return Some(Self::Exhausted);
        }
        if let Some(rest) = text.strip_prefix("chain:") {
            let (index, rest) = rest.split_once(':')?;
            let (harness, model) = rest.split_once(':')?;
            return Some(Self::Chain {
                index: index.parse().ok()?,
                harness: parse_harness(harness)?,
                model: Some(model.to_owned()).filter(|model| !model.is_empty()),
            });
        }
        if let Some(rest) = text.strip_prefix("switch:") {
            let (harness, account) = rest.split_once(':')?;
            return Some(Self::Switch { harness: parse_harness(harness)?, account: account.into() });
        }
        if let Some(to) = text.strip_prefix("step:") {
            return Some(Self::Step { to: to.into() });
        }
        parse_harness(text.strip_prefix("successor:")?).map(Self::Successor)
    }
}

fn parse_harness(text: &str) -> Option<HarnessId> {
    serde_json::from_value(serde_json::Value::String(text.into())).ok()
}

/// One login of one harness: a managed account, or the Default login.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct AccountRef<'a> {
    pub(crate) harness: HarnessId,
    /// `None` is the Default login.
    pub(crate) account_id: Option<&'a str>,
}

/// What fallback knows about remaining quota. The defaults know nothing, which
/// keeps the order that needs no quota data.
pub(crate) trait Headroom: Send + Sync {
    /// The share of quota `account` has left for `model`, up to the user's cap:
    /// positive means usable, zero or less means exhausted, `None` unknown.
    fn headroom(&self, _account: AccountRef<'_>, _model: Option<&str>) -> Option<f64> { None }

    /// Ids of the signed-in managed accounts of `harness`.
    fn accounts(&self, _harness: HarnessId) -> Vec<String> { Vec::new() }
}

/// A quota answer, with a number that means nothing read as unknown.
fn known(headroom: &dyn Headroom, harness: HarnessId, account: &str, model: Option<&str>) -> Option<f64> {
    let account = AccountRef { harness, account_id: Some(account).filter(|id| !id.is_empty()) };
    headroom.headroom(account, model).filter(|share| share.is_finite())
}

/// The account with the most quota left among `ids`; the first wins a tie.
fn best_account<'a>(
    headroom: &dyn Headroom, harness: HarnessId, ids: impl Iterator<Item = &'a str>, model: Option<&str>,
) -> Option<(f64, &'a str)> {
    ids.filter_map(|id| Some((known(headroom, harness, id, model)?, id)))
        .filter(|(share, _)| *share > 0.0)
        .reduce(|best, next| if next.0 > best.0 { next } else { best })
}

/// What a worker's limit is decided from.
struct WorkerLimit<'a> {
    code: &'a str,
    harness: HarnessId,
    /// The model the failed turn ran on; `None` is the harness default.
    model: Option<&'a str>,
    /// The account the chat is pinned to; empty is the Default login.
    account: &'a str,
    /// Accounts of this harness the lineage already ran on.
    used_accounts: &'a HashSet<String>,
    used_harnesses: &'a HashSet<HarnessId>,
    enabled: &'a [HarnessId],
}

/// The answer to a worker's limit, in the order the module docs give. `None`
/// for an error that is not a usage limit.
fn plan(limit: &WorkerLimit<'_>, headroom: &dyn Headroom) -> Option<Decision> {
    if !matches!(limit.code, "usage_5h" | "usage_weekly" | "usage_limit" | "usage_weekly_model") {
        return None;
    }
    let harness = limit.harness;
    let model = limit.model.or_else(|| harness.default_model());
    if supports_managed_accounts(harness) && limit.enabled.contains(&harness) {
        let ids = headroom.accounts(harness);
        // The Default login (empty) is last, so a managed account wins a tie.
        let others = ids.iter().map(String::as_str).filter(|id| !id.is_empty()).chain([""])
            .filter(|id| *id != limit.account && !limit.used_accounts.contains(*id));
        if let Some((_, account)) = best_account(headroom, harness, others, model) {
            return Some(Decision::Switch { harness, account: account.into() });
        }
    }
    // Only a per-model limit is cleared by another model of the same account.
    if limit.code == "usage_weekly_model" && harness == HarnessId::ClaudeCode
        && let Some(to) = model.and_then(cheaper_claude_model)
        && known(headroom, harness, limit.account, Some(to)).is_none_or(|share| share > 0.0)
    {
        return Some(Decision::Step { to: to.into() });
    }
    let claude_first = limit.enabled.iter().copied().filter(|h| *h == HarnessId::ClaudeCode);
    let others = limit.enabled.iter().copied().filter(|h| *h != HarnessId::ClaudeCode);
    let mut roomiest: Option<(f64, Decision)> = None;
    let mut unknown = None;
    for next in claude_first.chain(others)
        .filter(|h| *h != HarnessId::Mock && *h != harness && !limit.used_harnesses.contains(h))
    {
        let ids = if supports_managed_accounts(next) { headroom.accounts(next) } else { Vec::new() };
        let logins = std::iter::once("").chain(ids.iter().map(String::as_str).filter(|id| !id.is_empty()));
        match best_account(headroom, next, logins, next.default_model()) {
            Some((share, account)) => {
                if roomiest.as_ref().is_none_or(|(best, _)| share > *best) {
                    roomiest = Some((share, Decision::Switch { harness: next, account: account.into() }));
                }
            }
            // A harness whose Default login is known to be exhausted is skipped.
            None if known(headroom, next, "", next.default_model()).is_none() => {
                unknown.get_or_insert(Decision::Successor(next));
            }
            None => {}
        }
    }
    Some(roomiest.map(|(_, decision)| decision).or(unknown).unwrap_or(Decision::Report))
}

/// What to do with an account whose usage is being watched.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum DrainDecision {
    Continue,
    /// Let the running turn finish, then checkpoint and continue elsewhere.
    FinishTurnThenSwap,
}

/// The proactive turn-boundary drain: `used` and `hard_cap` are fractions of
/// the account's quota, `used` including any reserve for turns in flight.
/// Reaching the cap drains; a missing or meaningless number never does.
pub(crate) fn proactive_drain(used: Option<f64>, hard_cap: Option<f64>) -> DrainDecision {
    match (used, hard_cap) {
        (Some(used), Some(cap)) if used.is_finite() && cap.is_finite() && cap > 0.0 && used >= cap => {
            DrainDecision::FinishTurnThenSwap
        }
        _ => DrainDecision::Continue,
    }
}

/// Whether a chain entry's model names the model a chat runs on; no model
/// stands for the harness default and only equals no model.
fn same_model(entry: Option<&str>, chat: Option<&str>) -> bool {
    let norm = |model: Option<&str>| model.map(str::trim).filter(|m| !m.is_empty()).map(str::to_ascii_lowercase);
    norm(entry) == norm(chat)
}

fn harness_name(harness: HarnessId) -> String {
    serde_json::to_value(harness).ok().and_then(|v| v.as_str().map(str::to_owned)).unwrap_or_default()
}

fn base_key(chat: &str, entry: &str) -> String {
    format!("{LEDGER_KEY_PREFIX}credit-fallback:{chat}:{entry}")
}

fn successor_prefix(chat: &str) -> String {
    format!("{LEDGER_KEY_PREFIX}credit-fallback-succ:{chat}:")
}

/// The credit-fallback successor of `chat`, if it has one.
pub(crate) fn successor_of(workspace: &WorkspaceHost, chat: &str) -> Option<String> {
    let prefix = successor_prefix(chat);
    workspace.ledger_find_prefix(&prefix).ok().flatten()?.strip_prefix(&prefix).map(str::to_owned)
}

/// Whether `chat` was already continued by a credit-fallback successor.
pub(crate) fn has_successor(workspace: &WorkspaceHost, chat: &str) -> bool {
    workspace.ledger_find_prefix(&successor_prefix(chat)).ok().flatten().is_some()
}

/// Whether `chat` has any credit-fallback record.
pub(crate) fn has_record(workspace: &WorkspaceHost, chat: &str) -> bool {
    workspace.ledger_find_prefix(&format!("{LEDGER_KEY_PREFIX}credit-fallback:{chat}:")).ok().flatten().is_some()
}

fn lineage_prefix(chat: &str) -> String {
    format!("{LEDGER_KEY_PREFIX}credit-fallback-from:{chat}:")
}

/// The operation id of the successor for one (chat, error entry).
fn successor_operation(chat: &str, entry: &str) -> String {
    derive_id(&format!("{chat}:{entry}"), "credit-fallback-successor")
}

/// The operation id of a Manager's successor for one (chat, error entry).
/// Its label differs from the context-window hand-off's, so the two never share one.
fn manager_operation(chat: &str, entry: &str) -> String {
    derive_id(&format!("{chat}:{entry}"), "credit-fallback-manager")
}

/// Ledger prefix of the chain index a Manager chat holds; written for the
/// successor before its launch.
fn index_prefix(chat: &str) -> String {
    format!("{LEDGER_KEY_PREFIX}credit-fallback-index:{chat}:")
}

/// Finish the record of an error that something else (a manual Retry) moved
/// the chat past before its hand-off committed.
pub(crate) fn finish_superseded(workspace: &WorkspaceHost, chat: &str, entry: &str) {
    let key = format!("{}:done", base_key(chat, entry));
    if let Err(error) = workspace.ledger_mark(&key) {
        tracing::warn!(%key, %error, "credit fallback record could not be written");
    }
}

/// A Manager hand-off that was saved but keeps failing to launch: one notice in
/// the Manager chat and one Required Action on the project, once per record.
pub(crate) fn report_stuck(workspace: &WorkspaceHost, launch: &WorkItemLaunchService, chat: &str, entry: &str, why: &str) {
    let base = base_key(chat, entry);
    let marked = format!("{base}:stuck");
    if workspace.ledger_holds(&marked) { return; }
    let line = format!(
        "Credit fallback: Mast could not start the next Manager for chat {chat} ({why}). It keeps trying; the Manager may need a manual switch.");
    if let Err(error) = launch.notify_chat(chat, &derive_id(&base, "credit-fallback-stuck-notice"), &format!("[Mast system message: {line}]")) {
        tracing::warn!(%chat, %error, "credit fallback notice was not written");
    }
    if let Some(role) = workspace.standing_role_of_chat(chat)
        && let Err(error) = launch.raise_request(
            &role.scope_item_id, crate::stale_needs_you::STUCK_TEXT, &line,
            &derive_id(&base, "credit-fallback-stuck-request"))
    {
        tracing::warn!(%error, "credit fallback request could not be raised");
        return;
    }
    if let Err(error) = workspace.ledger_mark(&marked) {
        tracing::warn!(key = %marked, %error, "credit fallback record could not be written");
    }
}

#[derive(Debug, PartialEq, Eq)]
enum Outcome {
    /// Nothing to do for this chat right now.
    Ignore,
    /// Finished; do not look at this error again.
    Settled(String),
    /// A step could not finish yet; try again shortly.
    Retry,
    /// The limit resets soon: look again later without spending an attempt.
    Wait,
}

/// A worker whose usage limit resets within this long waits for the reset and
/// resumes on the same login instead of moving (C58).
const NEAR_RESET_MS: i64 = 30 * 60 * 1000;
/// How long past the reset a waiting worker may take to resume before the
/// fallback decides as usual.
const RESET_GRACE_MS: i64 = 2 * 60 * 1000;

/// Whether a limit resetting at `reset` is near enough at `now` to wait for.
fn waits_for_reset(reset: Option<i64>, now: i64) -> bool {
    reset.is_some_and(|at| at - now <= NEAR_RESET_MS && now < at.saturating_add(RESET_GRACE_MS))
}

/// How long a worker turn is held for quota before Mast looks at moving it
/// (C15, C58). Counted from when this host first saw the hold, so a restart
/// starts the count again.
pub(crate) const HOLD_DEADLINE_MS: i64 = 10 * 60 * 1000;

/// What to do with a turn held for quota.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum HeldTurn {
    /// Keep holding: before the deadline, or the limit resets soon and the
    /// reset wakes it.
    Wait,
    /// Keep holding and say so once: the policy is pinned freeze.
    Notice,
    /// Move the worker to a successor on a provider with room.
    Move,
}

/// What to do with a turn held for `held_for_ms`, from its hold receipt: the
/// limiting window's reset and the quota policy the gate held it under.
pub(crate) fn held_turn_action(held_for_ms: i64, receipt: &serde_json::Value, now_ms: i64) -> HeldTurn {
    if held_for_ms < HOLD_DEADLINE_MS {
        return HeldTurn::Wait;
    }
    let admission = &receipt["admission"];
    let reset = admission["limiting_reset_at"].as_str()
        .and_then(|at| chrono::DateTime::parse_from_rfc3339(at).ok())
        .map(|at| at.timestamp_millis());
    if waits_for_reset(reset, now_ms) {
        return HeldTurn::Wait;
    }
    if admission["policy"].as_str() == Some("pinnedFreeze") {
        return HeldTurn::Notice;
    }
    HeldTurn::Move
}

#[derive(Clone)]
pub(crate) struct CreditFallback {
    workspace: WorkspaceHost,
    sessions: SessionsEngine,
    launch: WorkItemLaunchService,
    wakes: OrchestratorWakes,
    host: DocHost,
    artifacts: ArtifactsService,
    headroom: Arc<dyn Headroom>,
}

/// The service without its loop, for a swap asked for outside the fallback
/// loop (the `swap_worker` tool, the hard-cap drain).
pub(crate) fn swapper(
    workspace: WorkspaceHost, sessions: SessionsEngine, launch: WorkItemLaunchService,
    wakes: OrchestratorWakes, host: DocHost, artifacts: ArtifactsService, headroom: Arc<dyn Headroom>,
) -> CreditFallback {
    CreditFallback { workspace, sessions, launch, wakes, host, artifacts, headroom }
}

/// Start the credit fallback loop with a quota source.
pub(crate) fn start_with_headroom(
    workspace: WorkspaceHost, sessions: SessionsEngine, launch: WorkItemLaunchService,
    wakes: OrchestratorWakes, host: DocHost, artifacts: ArtifactsService, headroom: Arc<dyn Headroom>,
) -> CancellationToken {
    let service = CreditFallback { workspace, sessions, launch, wakes, host, artifacts, headroom };
    let cancel = CancellationToken::new();
    let stopped = cancel.clone();
    let mut rx = service.sessions.watch_sessions();
    // Chats already errored now were errored before this host started.
    let baseline: HashMap<String, Option<String>> = rx.borrow().iter()
        .filter(|session| session.status == SessionStatus::Errored)
        .map(|session| (session.chat_id.clone(), service.sessions.errored_limit(&session.chat_id).map(|(entry, _)| entry)))
        .collect();
    tokio::spawn(async move {
        let mut settled: HashSet<(String, String)> = HashSet::new();
        let mut attempts: HashMap<String, u32> = HashMap::new();
        let mut recheck = tokio::time::interval(std::time::Duration::from_secs(1));
        recheck.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
        // Chats whose last step could not finish; a quiet tick revisits only these.
        // A decision made before a restart is finished even though the session
        // list does not show an errored chat until it runs again.
        let mut waiting: HashSet<String> = service.chats_with_a_record();
        let mut woke = true;
        loop {
            let mut chats: Vec<String> = waiting.iter().cloned().collect();
            if woke {
                chats.extend(rx.borrow().iter()
                    .filter(|session| session.status == SessionStatus::Errored && !waiting.contains(&session.chat_id))
                    .map(|session| session.chat_id.clone()));
            }
            for chat in chats {
                if stopped.is_cancelled() { return; }
                if attempts.get(&chat).is_some_and(|n| *n >= service.max_attempts(&chat)) {
                    if waiting.remove(&chat) { service.give_up(&chat).await; }
                    continue;
                }
                match service.step(&chat, &baseline, &settled).await {
                    Outcome::Settled(entry) => {
                        settled.insert((chat.clone(), entry));
                        attempts.remove(&chat);
                        waiting.remove(&chat);
                    }
                    Outcome::Retry => {
                        *attempts.entry(chat.clone()).or_default() += 1;
                        waiting.insert(chat);
                    }
                    Outcome::Wait => {
                        attempts.remove(&chat);
                        waiting.insert(chat);
                    }
                    Outcome::Ignore => {
                        attempts.remove(&chat);
                        waiting.remove(&chat);
                    }
                }
            }
            tokio::select! {
                _ = stopped.cancelled() => return,
                changed = rx.changed() => { if changed.is_err() { return; } woke = true; }
                _ = recheck.tick() => { woke = false; }
            }
        }
    });
    cancel
}

impl CreditFallback {
    fn holds(&self, key: &str) -> bool { self.workspace.ledger_holds(key) }

    /// How many attempts a chat's step gets before Mast gives up on it. A test
    /// hook shortens this so a test need not wait a minute.
    fn max_attempts(&self, chat: &str) -> u32 {
        if self.hooked("credit_fallback_attempts", chat) { 2 } else { MAX_ATTEMPTS }
    }

    /// Test hook: hold a step so a test can stop the host between two steps.
    fn hooked(&self, event: &str, chat: &str) -> bool {
        self.sessions.agent_tokens().manager_status().test_hook(event, chat)
    }

    fn mark(&self, key: &str) -> bool {
        match self.workspace.ledger_mark(key) {
            Ok(_) => true,
            Err(error) => { tracing::warn!(%key, %error, "credit fallback record could not be written"); false }
        }
    }

    /// Local worker and Manager chats that already hold a decision.
    fn chats_with_a_record(&self) -> HashSet<String> {
        let device = self.workspace.device_id().to_owned();
        self.workspace.read_chats().unwrap_or_default().into_iter()
            .filter(|chat| !chat.archived && chat.device_id == device)
            .filter(|chat| chat.parent_chat_id.is_some() || self.manager_role(&chat.id).is_some())
            .filter(|chat| has_record(&self.workspace, &chat.id))
            .map(|chat| chat.id)
            .collect()
    }

    /// The Manager role `chat` currently holds. The assistant's role, and a
    /// chat that was replaced, are not one.
    fn manager_role(&self, chat: &str) -> Option<StandingRole> {
        self.workspace.standing_role_of_chat(chat)
            .filter(|role| role.role == StandingRoleKind::Manager && role.current_chat_id.as_deref() == Some(chat))
    }

    fn recorded(&self, base: &str) -> Option<Decision> {
        let prefix = format!("{base}:decided:");
        let key = self.workspace.ledger_find_prefix(&prefix).ok().flatten()?;
        Decision::decode(key.strip_prefix(&prefix)?)
    }

    /// The chats of this chat's fallback lineage, itself included.
    fn lineage(&self, chat: &str) -> HashSet<String> {
        let mut seen = HashSet::new();
        let mut next = Some(chat.to_owned());
        while let Some(id) = next.take() {
            if !seen.insert(id.clone()) || seen.len() > 16 { break; }
            next = self.workspace.ledger_find_prefix(&lineage_prefix(&id)).ok().flatten()
                .and_then(|key| key.strip_prefix(&lineage_prefix(&id)).map(str::to_owned));
        }
        seen
    }

    /// Where `chat` sits in `chain`: the index recorded for it when it was
    /// started as a successor, else the first entry naming its harness and
    /// model. `None` when it is on no entry, so the walk starts at the top.
    fn chain_position(&self, chat: &str, chain: &[StandingRoleModel], harness: HarnessId, model: Option<&str>) -> Option<usize> {
        let prefix = index_prefix(chat);
        if let Some(index) = self.workspace.ledger_find_prefix(&prefix).ok().flatten()
            .and_then(|key| key.strip_prefix(&prefix)?.parse().ok())
        {
            return Some(index);
        }
        chain.iter().position(|entry| {
            parse_harness(&entry.harness) == Some(harness) && same_model(entry.model.as_deref(), model)
        })
    }

    /// A Manager's decision from its role's chain. `None` leaves it errored:
    /// an empty chain, another hand-off already owning the chat, or an error
    /// that is not a usage limit.
    fn decide_manager(&self, chat: &str, code: &str, config: &mast_proto::ChatConfig, role: &StandingRole) -> Option<Decision> {
        let chain = &role.fallback_chain;
        if chain.is_empty() { return None; }
        // A context-window hand-off already waiting finishes first; its
        // successor meets the same limit and moves on from there.
        let tokens = self.sessions.agent_tokens();
        if tokens.pending_handoffs.automatic_intents().iter().any(|intent| intent.source == chat) { return None; }
        // The model the failed turn ran on, not the chat's current one.
        let ran = self.sessions.last_request(chat).and_then(|request| request.model)
            .or_else(|| config.model.clone()).filter(|model| !model.trim().is_empty());
        let start = self.chain_position(chat, chain, config.harness, ran.as_deref()).map_or(0, |index| index + 1);
        let enabled = self.sessions.enabled_harnesses();
        let next = chain.iter().enumerate().skip(start).find_map(|(index, entry)| {
            let harness = parse_harness(&entry.harness)?;
            (harness != HarnessId::Mock && enabled.contains(&harness))
                .then(|| (index, harness, entry.model.clone().filter(|model| !model.trim().is_empty())))
        });
        let Some((index, harness, model)) = next else { return Some(Decision::Exhausted) };
        // The chain overrides the built-in ladder: a per-model limit steps in
        // place only when the next entry is the same Claude harness on a
        // cheaper model.
        if code == "usage_weekly_model" && harness == HarnessId::ClaudeCode && config.harness == HarnessId::ClaudeCode
            && let Some(to) = &model
        {
            let current = ran.unwrap_or_else(|| HarnessId::ClaudeCode.default_model().unwrap_or_default().into());
            if rung(to) < rung(&current) {
                return Some(Decision::Step { to: to.clone() });
            }
        }
        Some(Decision::Chain { index, harness, model })
    }

    fn decide(&self, chat: &str, code: &str, manager: Option<&StandingRole>) -> Option<Decision> {
        self.decide_with_headroom(chat, code, manager, self.headroom.as_ref())
    }

    fn decide_with_headroom(&self, chat: &str, code: &str, manager: Option<&StandingRole>, headroom: &dyn Headroom) -> Option<Decision> {
        if self.hooked("credit_fallback_decide", chat) { return None; }
        // A chat already continued elsewhere is not handed off a second time.
        if has_successor(&self.workspace, chat) { return None; }
        let config = self.workspace.chat_config(chat)?;
        if let Some(role) = manager {
            if !matches!(code, "usage_5h" | "usage_weekly" | "usage_limit" | "usage_weekly_model") { return None; }
            return self.decide_manager(chat, code, &config, role);
        }
        // The model the failed turn ran on, not the chat's current one: a turn
        // that raced a switch must not step down twice.
        let ran = self.sessions.last_request(chat).and_then(|request| request.model)
            .or_else(|| config.model.clone()).filter(|model| !model.trim().is_empty());
        let account = self.sessions.chat_account_pin(chat, config.harness).unwrap_or_default();
        let (mut used_harnesses, mut used_accounts) = (HashSet::new(), HashSet::new());
        for id in self.lineage(chat) {
            let Some(harness) = self.workspace.chat_config(&id).map(|c| c.harness) else { continue };
            used_harnesses.insert(harness);
            if harness == config.harness {
                used_accounts.extend(self.sessions.chat_account_pin(&id, harness));
            }
        }
        let enabled = self.sessions.enabled_harnesses();
        plan(
            &WorkerLimit {
                code, harness: config.harness, model: ran.as_deref(), account: &account,
                used_accounts: &used_accounts, used_harnesses: &used_harnesses, enabled: &enabled,
            },
            headroom,
        )
    }

    /// Out of attempts: say so once, so the Manager is not left guessing. The
    /// line has its own record, so a successor that starts after this (the
    /// decision is kept and the next start resumes it) still reports. A record
    /// the Manager was already told about (a switch that was reported before
    /// its re-run kept failing) gets no second, contradicting line, and no
    /// Required Action that says nothing is left to switch to.
    async fn give_up(&self, chat_id: &str) {
        let Some((entry, code)) = self.sessions.errored_limit(chat_id) else { return };
        let base = base_key(chat_id, &entry);
        tracing::debug!(chat = %chat_id, %entry, %code, max_attempts = self.max_attempts(chat_id),
            "credit fallback gave up on the chat's step; it is retried at the next start");
        let line = format!(
            "Credit fallback: chat {chat_id} hit {} and Mast could not switch it automatically; it needs a manual switch.",
            limit_label(&code));
        if !self.holds(&format!("{base}:reported")) {
            self.send(chat_id, &base, "gave-up-reported", "credit-fallback-gave-up-notice", &line).await;
        }
        // The Required Action says nothing is left to switch to, which is false
        // for a Manager whose switch was made and only the re-run keeps failing.
        if let Some(role) = self.manager_role(chat_id)
            && !matches!(self.recorded(&base), Some(Decision::Step { .. }))
        {
            self.escalate(&base, &role, &line);
        }
    }

    /// A Manager has no parent to tell, so a failure it cannot recover from
    /// also reaches the user as one Required Action on the project, once per
    /// (chat, error entry).
    fn escalate(&self, base: &str, role: &StandingRole, line: &str) -> bool {
        let raised = format!("{base}:escalated");
        if self.holds(&raised) { return true; }
        match self.launch.raise_request(
            &role.scope_item_id, crate::stale_needs_you::ESCALATION_TEXT, line,
            &derive_id(base, "credit-fallback-escalation"),
        ) {
            Ok(()) => self.mark(&raised),
            Err(error) => {
                tracing::warn!(%error, "credit fallback request could not be raised");
                false
            }
        }
    }

    async fn step(
        &self, chat_id: &str, baseline: &HashMap<String, Option<String>>, settled: &HashSet<(String, String)>,
    ) -> Outcome {
        let Ok(Some(chat)) = self.workspace.chat(chat_id) else { return Outcome::Ignore };
        let manager = self.manager_role(chat_id);
        if chat.archived || (chat.parent_chat_id.is_none() && manager.is_none())
            || chat.device_id != self.workspace.device_id() {
            return Outcome::Ignore;
        }
        let Some((entry, code)) = self.sessions.errored_limit(chat_id) else { return Outcome::Ignore };
        if settled.contains(&(chat_id.to_owned(), entry.clone())) { return Outcome::Ignore; }
        // An error already there when the host started is only resumed; a new
        // error entry on the same chat (a hand retry that failed again) is not.
        let allow_new = baseline.get(chat_id).is_none_or(|before| before.as_deref() != Some(entry.as_str()));
        let base = base_key(chat_id, &entry);
        if self.holds(&format!("{base}:done")) { return Outcome::Settled(entry); }
        if manager.is_none() && self.workspace.registry_row(mast_doc::KIND_WORK_ITEM_CHAT_ASSIGNMENTS, chat_id)
            .is_none_or(|row| row.deleted) {
            return Outcome::Ignore;
        }
        let decision = match self.recorded(&base) {
            Some(decision) => decision,
            None if !allow_new => return Outcome::Ignore,
            None => {
                if manager.is_none()
                    && waits_for_reset(self.sessions.usage_limit_reset(chat_id), chrono::Utc::now().timestamp_millis()) {
                    return Outcome::Wait;
                }
                let Some(decision) = self.decide(chat_id, &code, manager.as_ref()) else { return Outcome::Ignore };
                // Two writers racing here both read back the first record.
                if !self.mark(&format!("{base}:decided:{}", decision.encode())) { return Outcome::Retry; }
                self.recorded(&base).unwrap_or(decision)
            }
        };
        let line = match &decision {
            Decision::Step { to } => match self.apply_step(chat_id, &entry, &base, to).await {
                Ok(line) => line,
                Err(outcome) => return outcome,
            },
            Decision::Successor(harness) => match self.apply_successor(chat_id, &entry, &base, *harness, None, None, &code, None).await {
                Ok(line) => line,
                Err(outcome) => return outcome,
            },
            Decision::Switch { harness, account } => {
                match self.apply_successor(chat_id, &entry, &base, *harness, Some(account), None, &code, None).await {
                    Ok(line) => line,
                    Err(outcome) => return outcome,
                }
            }
            Decision::Report => Some(format!(
                "Credit fallback: chat {chat_id} ({}) hit {} and no other enabled harness is left; it needs credits or a manual switch.",
                harness_name(self.workspace.chat_config(chat_id).map(|c| c.harness).unwrap_or(HarnessId::Mock)), limit_label(&code))),
            Decision::Chain { index, harness, model } => {
                let Some(role) = &manager else { return Outcome::Ignore };
                match self.apply_chain(chat_id, &entry, &base, role, *index, *harness, model.as_deref(), &code).await {
                    Ok(line) => line,
                    Err(outcome) => return outcome,
                }
            }
            Decision::Exhausted => {
                let line = format!(
                    "Credit fallback: Manager chat {chat_id} hit {} and no usable entry is left in its fallback chain; it needs credits or a manual switch.",
                    limit_label(&code));
                self.report(chat_id, &base, &line).await;
                if manager.as_ref().is_some_and(|role| !self.escalate(&base, role, &line)) {
                    return Outcome::Retry;
                }
                None
            }
        };
        if let Some(line) = line { self.report(chat_id, &base, &line).await; }
        self.mark(&format!("{base}:done"));
        Outcome::Settled(entry)
    }

    /// One line to the Manager, at most once per record.
    async fn report(&self, chat_id: &str, base: &str, line: &str) {
        self.send(chat_id, base, "reported", "credit-fallback-notice", line).await;
    }

    /// One line to the Manager, at most once per `marker` of the record. A
    /// refusal (parent archived or on another device) is logged and counts as
    /// sent: it never clears by waiting. Delivery is at least once across a
    /// crash between the send and the mark. `label` keys a Manager's own
    /// notice, so two kinds of line never share one id.
    async fn send(&self, chat_id: &str, base: &str, marker: &str, label: &str, line: &str) {
        let reported = format!("{base}:{marker}");
        if self.holds(&reported) { return; }
        let has_parent = self.workspace.chat(chat_id).ok().flatten().is_some_and(|chat| chat.parent_chat_id.is_some());
        if has_parent {
            if let Err(error) = self.wakes.report_to_parent(chat_id, line).await {
                tracing::warn!(chat = %chat_id, %error, "credit fallback report was not delivered");
            }
        } else if let Err(error) = self.launch.notify_chat(
            chat_id, &derive_id(base, label), &format!("[Mast system message: {line}]"),
        ) {
            // A Manager has no parent; its own transcript is where the user looks.
            tracing::warn!(chat = %chat_id, %error, "credit fallback notice was not written");
        }
        self.mark(&reported);
    }

    /// Switch the model (unless the chat is already on `to` or cheaper), report
    /// and requeue.
    async fn apply_step(&self, chat_id: &str, entry: &str, base: &str, to: &str) -> Result<Option<String>, Outcome> {
        let _claim = SwapClaim::take(&self.workspace, chat_id).ok_or(Outcome::Retry)?;
        if worker_swap_holds_turn(&self.workspace, chat_id) { return Err(Outcome::Retry); }
        if successor_of(&self.workspace, chat_id).as_deref() == Some(worker_swap_successor(chat_id).as_str()) {
            return Err(Outcome::Ignore);
        }
        let switched = format!("{base}:switched");
        if !self.holds(&switched) {
            let Some(mut config) = self.workspace.chat_config(chat_id) else { return Err(Outcome::Ignore) };
            // A chat the user already moved to this rung or a cheaper one stays
            // where they put it; the turn still runs again.
            if config.model.as_deref().is_none_or(|current| rung(current) > rung(to)) {
                config.model = Some(to.into());
                if self.workspace.set_chat_config(chat_id, &config).is_err() { return Err(Outcome::Retry); }
            }
            if !self.mark(&switched) { return Err(Outcome::Retry); }
        }
        let landed = self.workspace.chat_config(chat_id).and_then(|config| config.model).unwrap_or_else(|| to.into());
        let line = format!(
            "Credit fallback: chat {chat_id} hit its per-model limit; it is on {landed} now and the turn runs again.");
        // Said as soon as the switch is durable: a manual Retry may take the
        // requeue's place, and the Manager should hear of the switch either way.
        self.report(chat_id, base, &line).await;
        if !self.holds(&format!("{base}:requeued")) {
            if self.hooked("credit_fallback_requeue", chat_id) { return Err(Outcome::Retry); }
            match self.sessions.retry_errored_turn(chat_id, entry).await {
                Ok(true) => {}
                // Someone else (a manual Retry) already ran this turn again.
                Ok(false) if self.sessions.errored_limit(chat_id).is_none_or(|(now, _)| now != entry) => {}
                Ok(false) | Err(_) => return Err(Outcome::Retry),
            }
            self.mark(&format!("{base}:requeued"));
        }
        Ok(Some(line))
    }

    #[allow(clippy::too_many_arguments)]
    async fn apply_successor(
        &self, chat_id: &str, entry: &str, base: &str, harness: HarnessId, account: Option<&str>,
        model: Option<&str>, code: &str, swap_item: Option<&str>,
    ) -> Result<Option<String>, Outcome> {
        let operation = successor_operation(chat_id, entry);
        let successor = derive_id(&operation, roles::CHAT);
        let created = format!("{base}:created");
        let same_harness = self.workspace.chat_config(chat_id).is_some_and(|config| config.harness == harness);
        if !self.holds(&created) {
            let _reactive = if is_swap(code) {
                if !self.launch.credit_successor_turn_started(&successor, &operation)
                    && (swap_source_blocker(&self.workspace, &self.sessions, chat_id, Some(&successor)).is_some()
                        || swap_source_item(&self.workspace, chat_id).as_deref() != swap_item)
                {
                    return Err(Outcome::Retry);
                }
                None
            } else {
                let claim = SwapClaim::take(&self.workspace, chat_id).ok_or(Outcome::Retry)?;
                if worker_swap_holds_turn(&self.workspace, chat_id) { return Err(Outcome::Retry); }
                if successor_of(&self.workspace, chat_id).as_deref() == Some(worker_swap_successor(chat_id).as_str()) {
                    return Err(Outcome::Ignore);
                }
                Some(claim)
            };
            let swap_committed = is_swap(code)
                && self.workspace.chat(chat_id).ok().flatten().and_then(|chat| chat.space_id)
                    .is_some_and(|space| self.workspace.completed_user_hand_off_to(
                        chat_id, &successor, self.workspace.device_id(), &space, Some(false),
                    ).as_deref() == Some(successor.as_str()));
            if !swap_committed {
                // Recorded before the launch so the new chat's own fallback never
                // returns to a harness this lineage already used.
                self.mark(&format!("{}{chat_id}", lineage_prefix(&successor)));
                // Pinned before the launch: a chat keeps its first pin, ahead of
                // its project's default account.
                if let Some(account) = account.filter(|_| supports_managed_accounts(harness))
                    && let Err(error) = self.sessions.pin_chat_account(&successor, harness, account)
                {
                    tracing::warn!(chat = %chat_id, %error, "credit fallback account could not be pinned yet");
                    return Err(Outcome::Retry);
                }
                if self.hooked("credit_fallback_successor", chat_id) { return Err(Outcome::Retry); }
                let saved = self.checkpoint_once(chat_id, base, code).await?;
                let mut prompt = successor_prompt(chat_id, code);
                if let Some((commit, repository)) = saved {
                    prompt.push_str(&checkpoint_note(&commit, &repository));
                }
                match self.launch.create_swap_successor(chat_id, &operation, harness, model, prompt, &self.wakes, swap_item).await {
                    Ok(reply) if is_swap(code) && reply.state != mast_proto::WorkItemLaunchState::Started => return Err(Outcome::Retry),
                    Ok(_) => {}
                    // The same operation with different inputs (the stalled chat's
                    // settings changed): fine only if the first attempt got its turn in.
                    Err(error) if !is_swap(code) && error.code == WorkOutlineErrorCode::OperationConflict
                        && self.launch.credit_successor_turn_queued(&successor, &operation) => {}
                    Err(error) => {
                        tracing::warn!(chat = %chat_id, %error, "credit fallback successor was not created yet");
                        return Err(Outcome::Retry);
                    }
                }
            }
            // After the launch, so a failed one never blocks the stalled chat.
            if is_swap(code) && self.hooked("worker_swap_provenance", chat_id) { return Err(Outcome::Retry); }
            if !self.mark(&format!("{}{successor}", successor_prefix(chat_id))) || !self.mark(&created) {
                return Err(Outcome::Retry);
            }
        }
        if is_swap(code) && self.hooked("worker_swap_created", chat_id) { return Err(Outcome::Retry); }
        self.settle_stalled(chat_id, base, &successor, is_swap(code))?;
        if is_swap(code) {
            let login = if account.is_some() { " on another account" } else { "" };
            return Ok(Some(format!(
                "Swap: chat {chat_id} {}; continued as chat {successor} on {}{login}. The old chat is kept.",
                limit_label(code), harness_name(harness))));
        }
        use crate::model_fit::{AttemptEnd, FailureKind, RunLink, RunLinkKind, TaskResult};
        self.wakes.capture_model_fit_attempt(
            chat_id, AttemptEnd::Interrupted(Some(TaskResult::Failed(FailureKind::QuotaOrRateLimit))),
            Some(RunLink { kind: RunLinkKind::CreditFallback, successor_chat_id: successor.clone() }),
        ).await;
        let login = if same_harness { " with another account" } else { "" };
        Ok(Some(format!(
            "Credit fallback: chat {chat_id} hit {}; continued as chat {successor} on {}{login}. The stalled chat is kept.",
            limit_label(code), harness_name(harness))))
    }

    /// The successor carries the work: the stalled chat stops counting as
    /// needing the user (its error text stays), says where it continued, and
    /// its open requests follow the work. Once per record, and every step is
    /// safe to repeat, so a restart that lost the marker finishes the rest.
    fn settle_stalled(&self, chat_id: &str, base: &str, successor: &str, strict: bool) -> Result<(), Outcome> {
        let settled = format!("{base}:settled");
        if self.holds(&settled) { return Ok(()); }
        let line = crate::stale_needs_you::continued_line(&self.workspace, successor);
        if let Err(error) = self.launch.notify_chat(chat_id, &derive_id(base, "credit-fallback-continued-notice"), &line) {
            // The status and the requests matter more than the line: settle anyway.
            tracing::warn!(chat = %chat_id, %error, "credit fallback continuation notice was not written");
            if strict { return Err(Outcome::Retry); }
        }
        crate::stale_needs_you::settle(&self.workspace, &self.sessions, chat_id, successor);
        if strict {
            self.host.persist_chat_now(chat_id).map_err(|_| Outcome::Retry)?;
            self.workspace.persist_registry_now().map_err(|_| Outcome::Retry)?;
        }
        if !self.mark(&settled) && strict { return Err(Outcome::Retry); }
        Ok(())
    }

    /// Save the stalled chat's worktree, once per record: the commit and the
    /// checkout it is of, or `None` when there is nothing to save or saving
    /// failed or hit its limits. That never holds the successor back, which
    /// starts in the same folder.
    async fn checkpoint_once(
        &self, chat_id: &str, base: &str, code: &str,
    ) -> Result<Option<(String, String)>, Outcome> {
        let prefix = format!("{base}:checkpoint:");
        if let Ok(Some(key)) = self.workspace.ledger_find_prefix(&prefix) {
            return Ok(key.strip_prefix(&prefix).and_then(|saved| saved.split_once(':'))
                .map(|(commit, repository)| (commit.to_owned(), repository.to_owned())));
        }
        let saved = match self.checkpoint_target(chat_id, code) {
            Some((worktree, request)) => {
                match tokio::task::spawn_blocking(move || save_outside_home(&worktree, &request)).await {
                    Ok(Ok(saved)) => saved,
                    Ok(Err(error)) => {
                        tracing::warn!(chat = %chat_id, %error, "credit fallback checkpoint was not saved");
                        None
                    }
                    Err(error) => {
                        tracing::warn!(chat = %chat_id, %error, "credit fallback checkpoint task failed");
                        None
                    }
                }
            }
            None => None,
        };
        let value = saved.as_ref().map_or_else(|| "none".into(), |(commit, repository)| format!("{commit}:{repository}"));
        if !self.mark(&format!("{prefix}{value}")) { return Err(Outcome::Retry); }
        Ok(saved)
    }

    /// The worktree the agent bound last that is still a checkout. The Changes
    /// pane's selection is what the user is looking at, so it is not used.
    fn bound_worktree(&self, chat_id: &str) -> Option<String> {
        self.workspace.chat_diff_targets(chat_id).ok().flatten()?.targets.into_iter()
            .filter(|target| target.source == ChatDiffTargetSource::Agent && Path::new(&target.path).join(".git").exists())
            .max_by_key(|target| target.bound_at)
            .map(|target| target.path)
    }

    /// Where the stalled chat works (its bound worktree, else its execution
    /// root) and what to record about it.
    fn checkpoint_target(&self, chat_id: &str, code: &str) -> Option<(PathBuf, CheckpointRequest)> {
        let item_id = self.workspace
            .registry_row(mast_doc::KIND_WORK_ITEM_CHAT_ASSIGNMENTS, chat_id)
            .filter(|row| !row.deleted)
            .and_then(|row| row.fields.get("workItemId").and_then(|v| v.as_str()).map(str::to_owned))?;
        let worktree = self.bound_worktree(chat_id)
            .or_else(|| self.workspace.checked_chat_execution_binding(chat_id).ok().flatten()
                .map(|binding| binding.resolved.configuration.execution_root))
            .or_else(|| self.workspace.chat(chat_id).ok().flatten().and_then(|chat| chat.cwd))?;
        let config = self.workspace.chat_config(chat_id)?;
        let model = self.sessions.last_request(chat_id).and_then(|request| request.model).or(config.model);
        let request = CheckpointRequest {
            item_id,
            chat_id: chat_id.to_owned(),
            account_id: self.sessions.chat_account_pin(chat_id, config.harness),
            harness: harness_name(config.harness),
            model,
            reason: code.to_owned(),
            note: if is_swap(code) {
                format!("Chat {chat_id} {}.", limit_label(code))
            } else {
                format!("Chat {chat_id} stopped on {}.", limit_label(code))
            },
        };
        Some((PathBuf::from(worktree), request))
    }

    /// Save the Manager's hand-off to chain entry `index` as an automatic
    /// hand-off intent. The automatic Manager hand-off loop launches it, so a
    /// lost reply, a retry and a restart all resume there from the intent file.
    #[allow(clippy::too_many_arguments)]
    async fn apply_chain(
        &self, chat_id: &str, entry: &str, base: &str, role: &StandingRole, index: usize,
        harness: HarnessId, model: Option<&str>, code: &str,
    ) -> Result<Option<String>, Outcome> {
        let operation = manager_operation(chat_id, entry);
        let successor = derive_id(&operation, roles::CHAT);
        let created = format!("{base}:created");
        if !self.holds(&created) {
            let pending = self.sessions.agent_tokens().pending_handoffs.automatic_intents().into_iter()
                .find(|intent| intent.source == chat_id);
            match pending {
                // Saved by an earlier pass that lost its mark.
                Some(intent) if intent.request.operation_id == operation => {}
                // Another hand-off owns the Manager: let it finish.
                Some(_) => return Err(Outcome::Ignore),
                None => {
                    if self.hooked("credit_fallback_successor", chat_id) { return Err(Outcome::Retry); }
                    // Before the intent, so the successor knows its place the
                    // moment it can run.
                    if !self.mark(&format!("{}{index}", index_prefix(&successor))) { return Err(Outcome::Retry); }
                    let intent = match self.manager_intent(chat_id, entry, &operation, role, harness, model).await {
                        Ok(intent) => intent,
                        Err(error) => {
                            tracing::warn!(chat = %chat_id, %error, "credit fallback hand-off could not be prepared yet");
                            return Err(Outcome::Retry);
                        }
                    };
                    match self.sessions.agent_tokens().pending_handoffs.remember_automatic(intent) {
                        Ok(true) => {}
                        // Another hand-off took the source between the check and the save.
                        Ok(false) => return Err(Outcome::Ignore),
                        Err(error) => {
                            tracing::warn!(chat = %chat_id, %error, "credit fallback hand-off intent could not be saved");
                            return Err(Outcome::Retry);
                        }
                    }
                }
            }
            if !self.mark(&created) { return Err(Outcome::Retry); }
        }
        Ok(Some(format!(
            "Credit fallback: this Manager hit {}; the project is handed to chat {successor} on {}{}.",
            limit_label(code), harness_name(harness), model.map(|m| format!(" ({m})")).unwrap_or_default())))
    }

    async fn manager_intent(
        &self, chat_id: &str, entry: &str, operation: &str, role: &StandingRole, harness: HarnessId, model: Option<&str>,
    ) -> Result<AutomaticHandoff, mast_proto::WorkOutlineError> {
        let missing = |what: &str| mast_proto::WorkOutlineError::new(WorkOutlineErrorCode::NotFound, what.to_owned());
        let chat = self.workspace.chat(chat_id).ok().flatten().ok_or_else(|| missing("The Manager chat was not found"))?;
        let space = chat.space_id.clone().ok_or_else(|| missing("The Manager chat has no Space"))?;
        let mut config = self.workspace.chat_config(chat_id).ok_or_else(|| missing("The Manager chat has no configuration"))?;
        // The chain entry's harness and model, not the stalled chat's.
        config.harness = harness;
        config.model = model.map(str::to_owned);
        config.reasoning = None;
        config.model_options.clear();
        let status = manager_status(&self.artifacts, &space, &role.scope_item_id)
            .unwrap_or_else(|| no_status_text(&self.host, chat_id));
        // Only what the user typed: Mast's own queued rows (a status nudge) are not theirs.
        let queued: Vec<_> = self.host.open(chat_id).ok().and_then(|handle| handle.doc().read_queue().ok())
            .unwrap_or_default().into_iter()
            .filter(|message| !message.text.starts_with(mast_proto::SYSTEM_MESSAGE_PREFIX)
                && !crate::doc_host::is_held_row(message))
            .collect();
        let shown: Vec<(String, usize)> = queued.iter()
            .map(|message| (message.text.clone(), message.attachments.len())).collect();
        let text = manager_successor_text(chat_id, &status, &shown);
        let request = CreateChatForWorkItemParams {
            work_item_id: role.scope_item_id.clone(),
            initial_prompt: WorkItemPrompt { text, attachments: Vec::new() },
            config: Some(config),
            execution_override: None,
            worktree_choice: None,
            operation_id: operation.to_owned(),
            parent_chat_id: None,
            target_device_id: None,
            account_id: None,
            standing_role: None,
            launch_role: None,
        };
        let tokens = self.sessions.agent_tokens();
        let observations = RoleObservations::capture(&self.workspace, &tokens, &chat);
        let mut intent = self.launch.prepare_automatic_handoff(&request, chat_id, &space, observations).await?;
        intent.credit_entry = Some(entry.to_owned());
        intent.carried = queued.iter().map(|message| message.id.clone()).collect();
        Ok(intent)
    }
}

/// The record entry a worker's swap lives under. A chat has one: the
/// `swap_worker` tool, the hard-cap drain and a repeat of either all read and
/// write the same keys, so only the first request for a chat is carried out.
const SWAP_ENTRY: &str = "swap";

/// A swap asked for by an orchestrator or by the hard-cap drain.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub(crate) struct SwapRequest {
    /// `None` keeps the chat's harness.
    pub(crate) harness: Option<HarnessId>,
    /// A managed account of the target harness; `None` is the project's default.
    pub(crate) account: Option<String>,
    /// `None` keeps the chat's model (on the same harness).
    pub(crate) model: Option<String>,
    /// Asked for by the drain, not by an orchestrator.
    pub(crate) drain: bool,
    pub(crate) reason: String,
}

impl SwapRequest {
    fn encode(&self) -> String {
        let hex: String = self.reason.bytes().map(|b| format!("{b:02x}")).collect();
        format!(
            "{}:{}:{}:{}:{hex}",
            if self.drain { "drain" } else { "manual" },
            self.harness.map(harness_name).unwrap_or_default(),
            self.account.as_ref().map_or_else(String::new, |id| format!("={id}")),
            self.model.as_deref().unwrap_or_default(),
        )
    }

    fn decode(text: &str) -> Option<Self> {
        let mut parts = text.splitn(5, ':');
        let drain = match parts.next()? { "drain" => true, "manual" => false, _ => return None };
        let harness = match parts.next()? { "" => None, name => Some(parse_harness(name)?) };
        let some = |text: &str| Some(text.to_owned()).filter(|text| !text.is_empty());
        let account = parts.next()?.strip_prefix('=').map(str::to_owned);
        let model = some(parts.next()?);
        let hex = parts.next()?;
        let bytes = (0..hex.len()).step_by(2)
            .map(|i| u8::from_str_radix(hex.get(i..i + 2)?, 16).ok())
            .collect::<Option<Vec<u8>>>()?;
        Some(Self { harness, account, model, drain, reason: String::from_utf8(bytes).ok()? })
    }
}

/// How a swap request ended.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum SwapOutcome {
    /// The successor exists. `checkpoint` is the saved commit and its checkout.
    Swapped { successor: String, checkpoint: Option<(String, String)>, replayed: bool },
    /// Recorded; it runs at the chat's next turn boundary.
    Scheduled,
}

const SWAP_REQUESTS: &str = "work-outline:worker-swap-request:";

fn swap_request_prefix(chat: &str, replacement: bool) -> String {
    let slot = if replacement { "manual" } else { "first" };
    format!("{SWAP_REQUESTS}{}:{chat}:{slot}:", chat.len())
}

fn recorded_swap(workspace: &WorkspaceHost, chat: &str, replacement: bool) -> Result<Option<String>, crate::EngineError> {
    workspace.ledger_find_prefix(&swap_request_prefix(chat, replacement))
}

#[derive(PartialEq, Eq)]
enum SwapTransition {
    Started(String),
    Cancelled,
}

fn swap_transition(workspace: &WorkspaceHost, key: &str) -> Result<Option<SwapTransition>, crate::EngineError> {
    let prefix = format!("{LEDGER_KEY_PREFIX}worker-swap-transition:{key}:");
    let Some(value) = workspace.ledger_find_prefix(&prefix)? else { return Ok(None) };
    match &value[prefix.len()..] {
        "cancelled" => Ok(Some(SwapTransition::Cancelled)),
        value => value.strip_prefix("started:").map(|item| Some(SwapTransition::Started(item.to_owned())))
            .ok_or_else(|| crate::EngineError::Other("invalid worker swap transition".into())),
    }
}

pub(crate) fn swap_source_item(workspace: &WorkspaceHost, chat: &str) -> Option<String> {
    workspace.registry_row(mast_doc::KIND_WORK_ITEM_CHAT_ASSIGNMENTS, chat)
        .filter(|row| !row.deleted)
        .and_then(|row| row.fields.get("workItemId").and_then(|value| value.as_str()).map(str::to_owned))
}

fn swap_progress_key(request: &str) -> String {
    format!("{LEDGER_KEY_PREFIX}worker-swap-progress:{request}")
}

fn terminal_swap_key(key: &str) -> String {
    format!("terminal:{key}")
}

fn active_swap(workspace: &WorkspaceHost, chat: &str) -> Result<Option<String>, crate::EngineError> {
    let Some(key) = recorded_swap(workspace, chat, false)? else { return Ok(None) };
    if swap_transition(workspace, &key)? == Some(SwapTransition::Cancelled) {
        return recorded_swap(workspace, chat, true);
    }
    Ok(Some(key))
}

/// Derive the successor from the source, including on restart after a claim.
pub(crate) fn worker_swap_successor(chat: &str) -> String {
    derive_id(&successor_operation(chat, SWAP_ENTRY), roles::CHAT)
}

/// A started swap owns the source's next-turn boundary until its successor
/// starts and settlement finishes. The claim is made under the dispatch lock.
pub(crate) fn worker_swap_holds_turn(workspace: &WorkspaceHost, chat: &str) -> bool {
    let check = || -> Result<bool, crate::EngineError> {
        let Some(key) = active_swap(workspace, chat)? else { return Ok(false) };
        Ok(!workspace.ledger_holds(&terminal_swap_key(&key))
            && matches!(swap_transition(workspace, &key)?, Some(SwapTransition::Started(_))))
    };
    check().unwrap_or_else(|error| {
        tracing::warn!(%chat, %error, "worker swap state could not be read");
        true
    })
}

/// The chat a successful worker swap continued `chat` as: the swap reached
/// `terminal` after its successor started and settled. A refused, cancelled or
/// failed swap, and one still running, has none, so the source keeps its queue
/// and runs it.
pub(crate) fn worker_swap_completed_to(workspace: &WorkspaceHost, chat: &str) -> Option<String> {
    let key = active_swap(workspace, chat).ok().flatten()?;
    let base = swap_progress_key(&key);
    let completed = workspace.ledger_holds(&terminal_swap_key(&key))
        && workspace.ledger_holds(&format!("{base}:settled"))
        && !workspace.ledger_holds(&format!("{base}:failed"))
        && matches!(swap_transition(workspace, &key), Ok(Some(SwapTransition::Started(_))));
    completed.then(|| worker_swap_successor(chat))
}

pub(crate) fn swap_source_blocker(workspace: &WorkspaceHost, sessions: &SessionsEngine, chat: &str, own: Option<&str>) -> Option<String> {
    let row = match workspace.chat(chat) {
        Ok(Some(row)) => row,
        _ => return Some("the chat was not found".into()),
    };
    if row.archived { return Some("the chat is archived".into()); }
    if row.device_id != workspace.device_id() {
        return Some("the chat runs on another device; swap it from that device".into());
    }
    if row.parent_chat_id.is_none() || workspace.chat_in_standing_role(chat) {
        return Some("only a worker chat can be swapped; a Manager or assistant hands off through its own role".into());
    }
    if swap_source_item(workspace, chat).is_none() {
        return Some("the chat has no work item".into());
    }
    for successor in [successor_of(workspace, chat), workspace.handed_off_to(chat)].into_iter().flatten() {
        if Some(successor.as_str()) != own {
            return Some(format!("the chat was already continued as chat {successor}"));
        }
    }
    if sessions.agent_tokens().pending_handoffs.automatic_intents().iter().any(|intent| intent.source == chat) {
        return Some("a hand-off of the chat is already pending".into());
    }
    None
}

/// One in-process continuation at a time per source and profile. Durable
/// request and transition records, rather than this lock, drive replay.
type RunningSwaps = std::sync::Mutex<HashSet<(PathBuf, String)>>;
static RUNNING_SWAPS: std::sync::LazyLock<RunningSwaps> =
    std::sync::LazyLock::new(Default::default);

struct SwapClaim((PathBuf, String));

impl SwapClaim {
    fn take(workspace: &WorkspaceHost, chat: &str) -> Option<Self> {
        let key = (workspace.store_root(), chat.to_owned());
        RUNNING_SWAPS.lock().unwrap_or_else(std::sync::PoisonError::into_inner)
            .insert(key.clone()).then(|| Self(key))
    }
}

impl Drop for SwapClaim {
    fn drop(&mut self) {
        RUNNING_SWAPS.lock().unwrap_or_else(std::sync::PoisonError::into_inner).remove(&self.0);
    }
}

impl CreditFallback {
    /// The harness `chat` runs on.
    pub(crate) fn chat_harness(&self, chat: &str) -> Option<HarnessId> {
        self.workspace.chat_config(chat).map(|config| config.harness)
    }

    pub(crate) fn pending_swaps(&self) -> Vec<String> {
        let mut chats = HashSet::new();
        match self.workspace.ledger_unfinished(SWAP_REQUESTS) {
            Ok(keys) => for key in keys {
                if let Some((length, chat_and_payload)) = key[SWAP_REQUESTS.len()..].split_once(':')
                    && let Ok(length) = length.parse::<usize>()
                    && let Some(chat) = chat_and_payload.get(..length)
                {
                    // A crash between cancellation and closing the index
                    // leaves an unfinished row whose outcome is already final.
                    if matches!(swap_transition(&self.workspace, &key), Ok(Some(SwapTransition::Cancelled))) {
                        if !self.hooked("worker_swap_cancelled", chat) {
                            self.mark(&terminal_swap_key(&key));
                        }
                        continue;
                    }
                    chats.insert(chat.to_owned());
                }
            },
            Err(error) => tracing::warn!(%error, "worker swap requests could not be recovered"),
        }
        chats.into_iter().collect()
    }

    fn finished_swap(&self, chat: &str, base: &str, replayed: bool) -> Result<SwapOutcome, String> {
        if self.holds(&format!("{base}:failed")) {
            return Err("the worker became ineligible before the successor could start".into());
        }
        let successor = worker_swap_successor(chat);
        let prefix = format!("{base}:checkpoint:");
        let checkpoint = self.workspace.ledger_find_prefix(&prefix).map_err(|error| error.to_string())?
            .and_then(|key| key.strip_prefix(&prefix).and_then(|saved| saved.split_once(':'))
                .map(|(commit, repository)| (commit.to_owned(), repository.to_owned())));
        Ok(SwapOutcome::Swapped { successor, checkpoint, replayed })
    }

    /// The swap the hard-cap drain would make for `chat`, if a destination
    /// has known positive headroom.
    pub(crate) fn drain_plan(&self, chat: &str) -> Option<SwapRequest> {
        if swap_source_blocker(&self.workspace, &self.sessions, chat, None).is_some()
            || recorded_swap(&self.workspace, chat, false).ok()?.is_some()
        {
            return None;
        }
        let Decision::Switch { harness, account } = self.decide_with_headroom(
            chat, "usage_limit", None, &KnownHeadroom(self.headroom.as_ref(), self.chat_harness(chat)?),
        )? else { return None };
        Some(SwapRequest { harness: Some(harness), account: Some(account), model: None, drain: true, reason: "provider at its hard cap".into() })
    }

    /// Move workers whose turn has been held for quota past
    /// [`HOLD_DEADLINE_MS`] (C15, C58). A limit that resets soon keeps the hold;
    /// pinned freeze, or no other provider with room, keeps it and tells the
    /// parent once. Otherwise the held turns are cancelled first, so they can
    /// never also run on this chat, and the worker moves through the swap path
    /// the hard-cap drain uses. Only a local worker chat with a work item
    /// moves. `first_seen` maps a held attempt to when this host first saw it.
    pub(crate) async fn move_held_turns(&self, first_seen: &mut HashMap<String, i64>) {
        let store = self.host.quota_store();
        let Ok(held) = store.quota_held_attempts() else { return };
        let now = chrono::Utc::now().timestamp_millis();
        first_seen.retain(|id, _| held.iter().any(|(attempt, _)| attempt == id));
        let mut moved: HashSet<String> = HashSet::new();
        for (attempt, chat) in held {
            let since = *first_seen.entry(attempt.clone()).or_insert(now);
            if moved.contains(&chat) { continue; }
            let Some(receipt) = store.quota_receipt(&attempt).ok().flatten()
                .and_then(|receipt| serde_json::from_str::<serde_json::Value>(&receipt).ok())
            else { continue };
            let action = held_turn_action(now - since, &receipt, now);
            if action == HeldTurn::Wait
                || swap_source_blocker(&self.workspace, &self.sessions, &chat, None).is_some()
            {
                continue;
            }
            let base = format!("{LEDGER_KEY_PREFIX}held-turn:{chat}:{attempt}");
            let minutes = (now - since) / 60_000;
            let plan = if action == HeldTurn::Move { self.drain_plan(&chat) } else { None };
            let Some(mut request) = plan else {
                let why = if action == HeldTurn::Notice {
                    "the quota policy is pinned freeze, so it stays on its provider"
                } else {
                    "no other enabled provider has room"
                };
                let line = format!("Quota hold: chat {chat} has been held for quota for {minutes} min and keeps holding: {why}.");
                self.send(&chat, &base, "held-notice", "held-turn-notice", &line).await;
                continue;
            };
            request.reason = "held for quota past its deadline".into();
            let target = request.harness.map(harness_name).unwrap_or_default();
            let reason = format!("Moved to a successor on {target} after {minutes} min held for quota");
            if self.host.cancel_chat_quota_holds(&chat, &reason).is_none() { continue; }
            moved.insert(chat.clone());
            match self.request_swap(&chat, request, false).await {
                Ok(outcome) => tracing::info!(%chat, ?outcome, "a worker held for quota was moved"),
                Err(error) => {
                    tracing::warn!(%chat, %error, "a worker held for quota could not be moved");
                    let line = format!(
                        "Quota hold: chat {chat} was held for quota for {minutes} min; its held turn was cancelled to move it, but the move failed: {error}. Resend its last instruction.");
                    self.send(&chat, &base, "move-failed", "held-turn-move-failed", &line).await;
                }
            }
        }
    }

    pub(crate) async fn request_swap(&self, chat: &str, mut request: SwapRequest, now: bool) -> Result<SwapOutcome, String> {
        {
            let _gate = self.launch.lock_gate().await;
            if active_swap(&self.workspace, chat).map_err(|error| error.to_string())?.is_none() {
                if let Some(blocker) = swap_source_blocker(&self.workspace, &self.sessions, chat, None) {
                    return Err(blocker);
                }
                let harness = request.harness.or_else(|| self.chat_harness(chat)).ok_or("the chat has no configuration")?;
                if harness == HarnessId::Mock || !self.sessions.enabled_harnesses().contains(&harness) {
                    return Err(format!("harness {} is not enabled on this device", harness_name(harness)));
                }
                if let Some(account) = request.account.as_deref().filter(|account| !account.is_empty())
                    && !self.sessions.has_managed_account(harness, account)
                {
                    return Err("unknown account for this agent".into());
                }
                request.harness = Some(harness);
                let replacement = recorded_swap(&self.workspace, chat, false).map_err(|error| error.to_string())?.is_some();
                if replacement && request.drain { return Ok(SwapOutcome::Scheduled); }
                // A started swap cannot be cancelled, so a target already over its cap would
                // hold the source until the provider recovers: refuse before the slot is claimed.
                let account = request.account.as_deref().unwrap_or("");
                if known(self.headroom.as_ref(), harness, account, request.model.as_deref()).is_some_and(|share| share <= 0.0) {
                    return Err(format!("{} is at its usage cap; swap again once it has room", harness_name(harness)));
                }
                self.workspace.ledger_claim(&swap_request_prefix(chat, replacement), &request.encode())
                    .map_err(|error| error.to_string())?;
            }
        }
        if now && self.sessions.turn_in_flight(chat) {
            let active = active_swap(&self.workspace, chat).map_err(|error| error.to_string())?;
            if active.is_some_and(|key| !self.holds(&terminal_swap_key(&key))) {
                self.sessions.interrupt(chat).await.map_err(|error| format!("the running turn could not be interrupted: {error}"))?;
                for _ in 0..50 {
                    if !self.sessions.turn_in_flight(chat) { break; }
                    tokio::time::sleep(std::time::Duration::from_millis(100)).await;
                }
            }
        }
        self.run_swap(chat).await
    }

    pub(crate) async fn finish_pending_swap(&self, chat: &str) {
        if let Err(error) = self.run_swap(chat).await {
            tracing::debug!(%chat, %error, "worker swap is waiting for recovery");
        }
    }

    async fn run_swap(&self, chat: &str) -> Result<SwapOutcome, String> {
        let Some(_claim) = SwapClaim::take(&self.workspace, chat) else { return Ok(SwapOutcome::Scheduled) };
        let (key, item) = {
            let _gate = self.launch.lock_gate().await;
            let Some(key) = active_swap(&self.workspace, chat).map_err(|error| error.to_string())? else { return Ok(SwapOutcome::Scheduled) };
            let transition = swap_transition(&self.workspace, &key).map_err(|error| error.to_string())?;
            if transition == Some(SwapTransition::Cancelled) {
                return Err("the swap was cancelled before starting".into());
            }
            if self.holds(&terminal_swap_key(&key)) { return self.finished_swap(chat, &swap_progress_key(&key), true); }
            if transition.is_none() && self.hooked("worker_swap_before_claim", chat) {
                return Ok(SwapOutcome::Scheduled);
            }
            let Some(_dispatch) = self.sessions.try_lock_dispatch(chat) else { return Ok(SwapOutcome::Scheduled) };
            if self.sessions.turn_in_flight(chat) || self.sessions.dispatch_reserved(chat) {
                return Ok(SwapOutcome::Scheduled);
            }
            let item = if let Some(SwapTransition::Started(item)) = transition {
                item
            } else {
                let prefix = format!("{LEDGER_KEY_PREFIX}worker-swap-transition:{key}:");
                if let Some(blocker) = swap_source_blocker(&self.workspace, &self.sessions, chat, None) {
                    if self.workspace.ledger_claim(&prefix, "cancelled").map_err(|error| error.to_string())?
                        && !self.hooked("worker_swap_cancelled", chat)
                    {
                        self.mark(&terminal_swap_key(&key));
                    }
                    return Err(blocker);
                }
                let Some(item) = swap_source_item(&self.workspace, chat) else { return Ok(SwapOutcome::Scheduled) };
                if !self.workspace.ledger_claim(&prefix, &format!("started:{item}")).map_err(|error| error.to_string())? {
                    return Ok(SwapOutcome::Scheduled);
                }
                item
            };
            (key, item)
        };
        if self.hooked("worker_swap_started", chat) { return Ok(SwapOutcome::Scheduled); }
        let base = swap_progress_key(&key);
        let operation = successor_operation(chat, SWAP_ENTRY);
        let successor = worker_swap_successor(chat);
        let blocker = swap_source_blocker(&self.workspace, &self.sessions, chat, Some(&successor)).or_else(|| {
            (swap_source_item(&self.workspace, chat).as_deref() != Some(item.as_str()))
                .then(|| "the worker changed work items during the swap".into())
        });
        if !self.holds(&format!("{base}:created"))
            && !self.launch.credit_successor_turn_queued(&successor, &operation)
            && let Some(blocker) = blocker
        {
            if self.mark(&format!("{base}:failed")) {
                self.mark(&terminal_swap_key(&key));
            }
            self.host.kick_drains();
            // A drain the started swap refused armed no retry: the source runs its own rows now.
            self.host.forward_handed_off_queue_soon(chat);
            return Err(blocker);
        }
        let replacement = key.starts_with(&swap_request_prefix(chat, true));
        let prefix = swap_request_prefix(chat, replacement);
        let request = key.strip_prefix(&prefix).and_then(SwapRequest::decode).ok_or("the recorded swap request could not be read")?;
        let harness = request.harness.ok_or("the recorded swap has no target harness")?;
        let code = if request.drain { DRAIN_CODE } else { SWAP_CODE };
        let line = match self.apply_successor(
            chat, SWAP_ENTRY, &base, harness, request.account.as_deref(), request.model.as_deref(), code, Some(&item),
        ).await {
            Ok(line) => line,
            Err(Outcome::Retry) => return Ok(SwapOutcome::Scheduled),
            Err(_) => return Err("the swap does not apply to this chat".into()),
        };
        if let Some(line) = line { self.report(chat, &base, &line).await; }
        if !self.holds(&format!("{base}:settled")) || !self.holds(&format!("{base}:reported"))
            || !self.mark(&terminal_swap_key(&key))
        {
            return Ok(SwapOutcome::Scheduled);
        }
        self.host.kick_drains();
        // What reached the source while the swap held its turn goes to the successor.
        self.host.forward_handed_off_queue_soon(chat);
        self.finished_swap(chat, &base, false)
    }
}

struct KnownHeadroom<'a>(&'a dyn Headroom, HarnessId);

impl Headroom for KnownHeadroom<'_> {
    fn headroom(&self, account: AccountRef<'_>, model: Option<&str>) -> Option<f64> {
        if account.harness == self.1 { return Some(0.0); }
        Some(self.0.headroom(account, model).filter(|value| value.is_finite()).unwrap_or(0.0))
    }

    fn accounts(&self, harness: HarnessId) -> Vec<String> {
        self.0.accounts(harness)
    }
}

/// Where a Claude model sits on the fallback ladder; higher is dearer. A model
/// that is not on it counts as dearest, so a step down always applies to it.
fn rung(model: &str) -> u8 {
    let model = model.to_ascii_lowercase();
    if model.contains("haiku") { 0 } else if model.contains("sonnet") { 1 } else { 2 }
}

/// The codes a swap (an orchestrator's `swap_worker` or the hard-cap drain)
/// uses where a usage limit's code would be.
pub(crate) const SWAP_CODE: &str = "swap";
pub(crate) const DRAIN_CODE: &str = "drain";

fn is_swap(code: &str) -> bool {
    code == SWAP_CODE || code == DRAIN_CODE
}

fn limit_label(code: &str) -> &'static str {
    match code {
        SWAP_CODE => "was swapped to a new chat by its orchestrator",
        DRAIN_CODE => "was moved off its provider before the hard cap",
        "usage_5h" => "its 5-hour usage limit",
        "usage_weekly" | "usage_weekly_model" => "its weekly usage limit",
        _ => "out of credits or at its usage limit",
    }
}

/// Checkpoint `worktree` and return the commit and the checkout's top folder. A
/// repository rooted at the home folder is left alone: saving it would read
/// everything the user owns.
fn save_outside_home(
    worktree: &Path, request: &CheckpointRequest,
) -> Result<Option<(String, String)>, crate::EngineError> {
    let home = std::env::var_os("HOME").and_then(|home| std::fs::canonicalize(home).ok());
    let root = std::fs::canonicalize(worktree)?.ancestors()
        .find(|dir| dir.join(".git").exists()).map(Path::to_path_buf);
    match root {
        Some(root) if home.as_ref() != Some(&root) => {
            let saved = task_checkpoint::save(&root, request)?;
            Ok(Some((saved.checkpoint.commit, root.display().to_string())))
        }
        _ => Ok(None),
    }
}

fn checkpoint_note(commit: &str, repository: &str) -> String {
    format!(
        " The checkout at {repository} was saved when it stopped, uncommitted and untracked files included, as commit {commit} under refs/mast/wip. \
Keep using that checkout as it is. Only if it is gone or damaged, restore the commit into a new worktree of the same repository \
(git worktree add -b <branch> <folder> {commit}, then git reset --soft {commit}^ inside it)."
    )
}

/// The Manager successor's first prompt after a credit stop: the status as
/// history, then the messages the user had queued, which are current.
fn manager_successor_text(chat_id: &str, status: &str, queued: &[(String, usize)]) -> String {
    let status = crate::automatic_manager_handoff::without_history_header(status);
    let mut text = format!(
        "{}\n\nContinue this project. The previous Manager, chat {chat_id}, stopped because its harness ran out of credits or hit a usage limit. \
Use the latest Manager status:\n\n{status}",
        mast_proto::HANDOFF_HISTORY_HEADER);
    if !queued.is_empty() {
        text.push_str("\n\nCurrent messages from the user, not history: the user had queued these for the previous Manager. It never read them, so answer them now:");
        for (message, attachments) in queued {
            text.push_str(&format!("\n- {}", message.chars().take(2000).collect::<String>()));
            if *attachments > 0 {
                text.push_str(&format!(" ({attachments} attachment(s) stayed in chat {chat_id})"));
            }
        }
    }
    text
}

fn successor_prompt(stalled: &str, code: &str) -> String {
    if is_swap(code) {
        return format!(
            "{header}\n\nChat {stalled} was working on this work item and was swapped to this chat ({}). \
Continue its work. {facts} Use the read_chat tool for that. \
Then call bind_chat_worktree for the worktree. Do not redo work that is already committed. \
Leave chat {stalled} as it is.",
            if code == DRAIN_CODE { "its provider is at the hard usage cap" } else { "its orchestrator asked for a swap" },
            header = mast_proto::HANDOFF_HISTORY_HEADER,
            facts = mast_proto::HANDOFF_READ_FOR_FACTS);
    }
    format!(
        "{header}\n\nChat {stalled} was working on this work item and stopped because its harness ran out of credits or hit a usage limit. \
Continue its work. {facts} Use the read_chat tool for that. \
Then call bind_chat_worktree for the worktree. Do not redo work that is already committed. \
Leave chat {stalled} as it is.",
        header = mast_proto::HANDOFF_HISTORY_HEADER,
        facts = mast_proto::HANDOFF_READ_FOR_FACTS,
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    struct UnknownHeadroom;

    impl Headroom for UnknownHeadroom {}

    /// C15/C58: a held turn waits out its deadline and a near reset; then it
    /// moves under balanced failover, or only raises a notice when pinned.
    #[test]
    fn a_held_turn_moves_after_its_deadline_unless_pinned_or_resetting() {
        let now = chrono::DateTime::parse_from_rfc3339("2026-12-02T12:00:00Z").unwrap().timestamp_millis();
        let at = |mins: i64| chrono::DateTime::from_timestamp_millis(now + mins * 60_000).unwrap().to_rfc3339();
        let receipt = |policy: &str, reset: Option<String>| serde_json::json!({
            "admission": { "policy": policy, "limiting_reset_at": reset, "verdict": "capped" },
        });
        let past = HOLD_DEADLINE_MS;
        let balanced = |reset| held_turn_action(past, &receipt("balancedFailover", reset), now);
        assert_eq!(held_turn_action(past - 1, &receipt("balancedFailover", None), now), HeldTurn::Wait);
        assert_eq!(balanced(None), HeldTurn::Move, "an unknown reset (no reading) moves");
        assert_eq!(balanced(Some(at(10))), HeldTurn::Wait, "a reset 10 min away wakes it");
        assert_eq!(balanced(Some(at(120))), HeldTurn::Move);
        assert_eq!(balanced(Some(at(-5))), HeldTurn::Move, "a reset long past did not wake it");
        assert_eq!(held_turn_action(past, &receipt("pinnedFreeze", Some(at(120))), now), HeldTurn::Notice);
        assert_eq!(held_turn_action(past, &receipt("pinnedFreeze", Some(at(5))), now), HeldTurn::Wait);
    }

    #[test]
    fn a_swap_request_round_trips_through_its_ledger_key() {
        for request in [
            SwapRequest::default(),
            SwapRequest { harness: Some(HarnessId::Codex), drain: true, reason: "provider at its hard cap".into(), ..Default::default() },
            SwapRequest {
                harness: Some(HarnessId::ClaudeCode), account: Some("acct-1".into()), model: Some("claude-sonnet-5-5".into()),
                drain: false, reason: "a: reason, with : colons and ünïcode".into(),
            },
        ] {
            assert_eq!(SwapRequest::decode(&request.encode()), Some(request));
        }
        assert_eq!(SwapRequest::decode("later:::: "), None);
        assert_eq!(SwapRequest::decode("manual:nonsense:::"), None);
        assert_eq!(SwapRequest::decode("manual::::zz"), None);
    }

    #[test]
    fn a_swap_is_told_apart_from_a_usage_limit() {
        assert!(is_swap(SWAP_CODE) && is_swap(DRAIN_CODE) && !is_swap("usage_limit"));
        assert!(successor_prompt("chat-a", DRAIN_CODE).contains("hard usage cap"));
        assert!(successor_prompt("chat-a", SWAP_CODE).contains("asked for a swap"));
        assert!(successor_prompt("chat-a", "usage_limit").contains("ran out of credits"));
        // A swap never reads as a usage-limit step.
        assert_eq!(plan_code_for_swap(), None);
    }

    fn plan_code_for_swap() -> Option<Decision> {
        let (used_accounts, used_harnesses) = (HashSet::new(), HashSet::new());
        let enabled = [HarnessId::ClaudeCode, HarnessId::Codex];
        plan(
            &WorkerLimit {
                code: SWAP_CODE, harness: HarnessId::ClaudeCode, model: None, account: "",
                used_accounts: &used_accounts, used_harnesses: &used_harnesses, enabled: &enabled,
            },
            &UnknownHeadroom,
        )
    }

    #[test]
    fn queued_user_messages_are_labelled_current_below_the_history_header() {
        let text = manager_successor_text("chat-a", "STATUS", &[("Do the thing".to_owned(), 1)]);
        assert!(text.starts_with(mast_proto::HANDOFF_HISTORY_HEADER));
        let history = text.find("STATUS").unwrap();
        let current = text.find("Current messages from the user, not history").unwrap();
        assert!(history < current);
        assert!(text[current..].contains("- Do the thing (1 attachment(s) stayed in chat chat-a)"));
        assert!(!manager_successor_text("chat-a", "STATUS", &[]).contains("Current messages"));
    }

    #[test]
    fn the_successor_prompt_is_history_and_keeps_its_working_rules() {
        let text = successor_prompt("chat-a", "usage_limit");
        assert!(text.starts_with(mast_proto::HANDOFF_HISTORY_HEADER));
        assert!(text.contains(mast_proto::HANDOFF_READ_FOR_FACTS));
        assert!(text.contains("bind_chat_worktree"));
        assert!(text.contains("Do not redo work that is already committed"));
        assert!(!text.contains("remaining task"));
    }

    #[test]
    fn a_decision_round_trips_through_its_ledger_key() {
        for decision in [
            Decision::Step { to: "claude-sonnet-5-5".into() },
            Decision::Successor(HarnessId::Codex),
            Decision::Report,
            Decision::Exhausted,
            Decision::Chain { index: 2, harness: HarnessId::ClaudeCode, model: Some("claude-sonnet-5-5".into()) },
            Decision::Chain { index: 0, harness: HarnessId::Codex, model: None },
        ] {
            assert_eq!(Decision::decode(&decision.encode()), Some(decision));
        }
        assert_eq!(Decision::decode("successor:nonsense"), None);
        assert_eq!(Decision::decode("chain:x:codex:"), None);
        assert_eq!(Decision::decode("chain:1:nonsense:"), None);
    }

    #[test]
    fn a_chain_decision_keeps_a_model_that_contains_a_colon() {
        let decision = Decision::Chain { index: 1, harness: HarnessId::Opencode, model: Some("provider:model:7".into()) };
        assert_eq!(Decision::decode(&decision.encode()), Some(decision));
    }

    #[test]
    fn the_manager_operation_is_stable_valid_and_not_the_context_window_one() {
        let op = manager_operation("chat", "entry");
        assert_eq!(op, manager_operation("chat", "entry"));
        assert_ne!(op, manager_operation("chat", "other"));
        assert!(op.len() <= 64 && op.chars().all(|c| c.is_ascii_alphanumeric()));
        assert_ne!(op, derive_id("chat:entry", "automatic-manager-handoff"));
        assert_ne!(op, successor_operation("chat", "entry"));
    }

    #[test]
    fn a_chain_model_matches_a_chat_model_only_on_the_same_name() {
        assert!(same_model(Some("Claude-Sonnet-5-5"), Some("claude-sonnet-5-5")));
        assert!(same_model(None, Some("  ")));
        assert!(same_model(None, None));
        assert!(!same_model(Some("claude-opus-5-5"), Some("claude-sonnet-5-5")));
        assert!(!same_model(None, Some("claude-sonnet-5-5")));
    }

    #[test]
    fn the_successor_operation_is_stable_and_valid() {
        let op = successor_operation("chat", "entry");
        assert_eq!(op, successor_operation("chat", "entry"));
        assert_ne!(op, successor_operation("chat", "other"));
        assert!(op.len() <= 64 && op.chars().all(|c| c.is_ascii_alphanumeric()));
    }

    /// Scripted quota: accounts per harness, and a share per (harness, account,
    /// model); an empty account is the Default login and `*` matches any model.
    #[derive(Default)]
    struct Quota {
        accounts: Vec<(HarnessId, &'static str)>,
        shares: Vec<(HarnessId, &'static str, &'static str, f64)>,
    }

    impl Headroom for Quota {
        fn headroom(&self, account: AccountRef<'_>, model: Option<&str>) -> Option<f64> {
            self.shares.iter().find(|(harness, id, wanted, _)| {
                *harness == account.harness && *id == account.account_id.unwrap_or_default()
                    && (*wanted == "*" || Some(*wanted) == model)
            }).map(|(.., share)| *share)
        }

        fn accounts(&self, harness: HarnessId) -> Vec<String> {
            self.accounts.iter().filter(|(h, _)| *h == harness).map(|(_, id)| (*id).to_owned()).collect()
        }
    }

    const OPUS: &str = "claude-opus-5-5";
    const CLAUDE: HarnessId = HarnessId::ClaudeCode;
    const CODEX: HarnessId = HarnessId::Codex;
    const CURSOR: HarnessId = HarnessId::Cursor;

    fn planned(quota: &dyn Headroom, code: &str, harness: HarnessId, model: &str, used_accounts: &[&str]) -> Option<Decision> {
        let used_accounts = used_accounts.iter().map(|id| (*id).to_owned()).collect();
        plan(
            &WorkerLimit {
                code, harness, model: Some(model), account: "current", used_accounts: &used_accounts,
                used_harnesses: &HashSet::from([harness]), enabled: &[HarnessId::Mock, CURSOR, CODEX, CLAUDE],
            },
            quota,
        )
    }

    fn switch(harness: HarnessId, account: &str) -> Option<Decision> {
        Some(Decision::Switch { harness, account: account.into() })
    }

    fn step_to_sonnet() -> Option<Decision> {
        Some(Decision::Step { to: cheaper_claude_model(OPUS).unwrap().into() })
    }

    #[test]
    fn a_switch_decision_round_trips_through_its_ledger_key() {
        for account in ["", "acc-1", "a:b"] {
            let decision = Decision::Switch { harness: CODEX, account: account.into() };
            assert_eq!(Decision::decode(&decision.encode()), Some(decision));
        }
        assert_eq!(Decision::decode("switch:nonsense:a"), None);
        assert_eq!(Decision::decode("switch:codex"), None);
    }

    #[test]
    fn another_account_comes_before_a_step_down_which_comes_before_another_harness() {
        let mut quota = Quota {
            accounts: vec![(CLAUDE, "current"), (CLAUDE, "low"), (CLAUDE, "high")],
            shares: vec![(CLAUDE, "current", "*", 0.5), (CLAUDE, "low", "*", 0.1), (CLAUDE, "high", "*", 0.4),
                (CODEX, "", "*", 0.9)],
        };
        assert_eq!(planned(&quota, "usage_weekly_model", CLAUDE, OPUS, &[]), switch(CLAUDE, "high"));
        assert_eq!(planned(&quota, "usage_weekly", CLAUDE, OPUS, &[]), switch(CLAUDE, "high"));
        // The lineage never returns to an account it ran on.
        assert_eq!(planned(&quota, "usage_5h", CLAUDE, OPUS, &["high"]), switch(CLAUDE, "low"));
        assert_eq!(planned(&quota, "usage_weekly_model", CLAUDE, OPUS, &["high", "low"]), step_to_sonnet());
        // An account-wide limit never steps down.
        assert_eq!(planned(&quota, "usage_weekly", CLAUDE, OPUS, &["high", "low"]), switch(CODEX, ""));
        // An alternate account with nothing left is not one.
        quota.shares = vec![(CLAUDE, "low", "*", 0.0), (CLAUDE, "high", "*", -0.2)];
        assert_eq!(planned(&quota, "usage_weekly_model", CLAUDE, OPUS, &[]), step_to_sonnet());
    }

    #[test]
    fn the_default_login_is_an_alternate_only_when_its_quota_is_known() {
        let mut quota = Quota { accounts: vec![(CLAUDE, "other")], shares: vec![(CLAUDE, "", "*", 0.5)] };
        assert_eq!(planned(&quota, "usage_weekly", CLAUDE, OPUS, &[]), switch(CLAUDE, ""));
        // Already used by this lineage, or tied with a managed account.
        assert_eq!(planned(&quota, "usage_weekly_model", CLAUDE, OPUS, &[""]), step_to_sonnet());
        quota.shares.push((CLAUDE, "other", "*", 0.5));
        assert_eq!(planned(&quota, "usage_weekly", CLAUDE, OPUS, &[]), switch(CLAUDE, "other"));
        quota.shares = vec![(CLAUDE, "", "*", 0.0)];
        assert_eq!(planned(&quota, "usage_weekly_model", CLAUDE, OPUS, &[]), step_to_sonnet());
    }

    #[test]
    fn an_account_is_judged_for_the_model_that_hit_the_limit() {
        let quota = Quota {
            accounts: vec![(CLAUDE, "other")],
            shares: vec![(CLAUDE, "other", OPUS, 0.0), (CLAUDE, "other", "*", 0.8)],
        };
        assert_eq!(planned(&quota, "usage_weekly_model", CLAUDE, OPUS, &[]), step_to_sonnet());
    }

    #[test]
    fn a_step_down_is_skipped_when_the_account_has_nothing_left_or_there_is_no_cheaper_model() {
        let sonnet = cheaper_claude_model(OPUS).unwrap();
        let quota = Quota { accounts: Vec::new(), shares: vec![(CLAUDE, "current", sonnet, 0.0)] };
        assert_eq!(planned(&quota, "usage_weekly_model", CLAUDE, OPUS, &[]), Some(Decision::Successor(CURSOR)));
        let haiku = cheaper_claude_model(sonnet).unwrap();
        assert_eq!(planned(&UnknownHeadroom, "usage_weekly_model", CLAUDE, haiku, &[]), Some(Decision::Successor(CURSOR)));
        // Only Claude has per-model limits.
        assert_eq!(planned(&UnknownHeadroom, "usage_weekly_model", CODEX, "gpt-5", &[]), Some(Decision::Successor(CLAUDE)));
    }

    #[test]
    fn another_harness_is_the_one_with_the_most_quota_left() {
        let mut quota = Quota {
            accounts: vec![(CLAUDE, "work")],
            shares: vec![(CLAUDE, "", "*", 0.2), (CLAUDE, "work", "*", 0.3), (CURSOR, "", "*", 0.7)],
        };
        assert_eq!(planned(&quota, "usage_limit", CODEX, "gpt-5", &[]), switch(CURSOR, ""));
        quota.shares[2].3 = 0.25;
        assert_eq!(planned(&quota, "usage_limit", CODEX, "gpt-5", &[]), switch(CLAUDE, "work"));
        // Known quota beats unknown.
        quota.shares = vec![(CURSOR, "", "*", 0.1)];
        assert_eq!(planned(&quota, "usage_limit", CODEX, "gpt-5", &[]), switch(CURSOR, ""));
        // An exhausted harness is skipped.
        quota.shares = vec![(CLAUDE, "", "*", 0.0)];
        assert_eq!(planned(&quota, "usage_limit", CODEX, "gpt-5", &[]), Some(Decision::Successor(CURSOR)));
        quota.shares = vec![(CLAUDE, "", "*", 0.0), (CLAUDE, "work", "*", 0.0), (CURSOR, "", "*", 0.0)];
        assert_eq!(planned(&quota, "usage_limit", CODEX, "gpt-5", &[]), Some(Decision::Report));
    }

    #[test]
    fn unknown_quota_keeps_the_order_that_needs_none() {
        // Accounts with no quota data are never switched to.
        let listed = Quota { accounts: vec![(CLAUDE, "other"), (CODEX, "second")], shares: Vec::new() };
        let broken = Quota { accounts: listed.accounts.clone(), shares: vec![(CLAUDE, "other", "*", f64::NAN)] };
        for quota in [&UnknownHeadroom as &dyn Headroom, &listed, &broken] {
            assert_eq!(planned(quota, "usage_weekly_model", CLAUDE, OPUS, &[]), step_to_sonnet());
            assert_eq!(planned(quota, "usage_weekly", CLAUDE, OPUS, &[]), Some(Decision::Successor(CURSOR)));
            assert_eq!(planned(quota, "usage_limit", CODEX, "gpt-5", &[]), Some(Decision::Successor(CLAUDE)));
            assert_eq!(planned(quota, "rate_limit", CURSOR, "auto", &[]), None);
        }
    }

    #[test]
    fn the_drain_starts_at_the_cap_and_never_on_missing_numbers() {
        use DrainDecision::{Continue, FinishTurnThenSwap};
        assert_eq!(proactive_drain(Some(0.79), Some(0.8)), Continue);
        assert_eq!(proactive_drain(Some(0.8), Some(0.8)), FinishTurnThenSwap);
        assert_eq!(proactive_drain(Some(1.2), Some(0.8)), FinishTurnThenSwap);
        for (used, cap) in [(None, Some(0.8)), (Some(0.9), None), (Some(f64::NAN), Some(0.8)),
            (Some(f64::INFINITY), Some(0.8)), (Some(0.0), Some(0.0))]
        {
            assert_eq!(proactive_drain(used, cap), Continue, "{used:?} {cap:?}");
        }
    }
}
