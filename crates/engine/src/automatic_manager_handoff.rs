//! Automatic context-window handoff for locally hosted standing roles.
//!
//! A Manager's normal completed turn at 80% requests a status checkpoint; a
//! subsequent completed checkpoint turn hands off only after a newer status is
//! visible. At 92% the last available status is used immediately. An Assistant
//! has no status artifact: it hands off on the first idle turn at 80%, and its
//! successor reads the preceding chat.

use std::collections::{HashMap, HashSet};

use mast_proto::{Session, SessionStatus, StandingRole, StandingRoleKind, StandingRoleState, WorkItemLaunchState};
use mast_proto::work_outline::WorkOutlineErrorCode;
use tokio_util::sync::CancellationToken;

use crate::artifacts::ArtifactsService;
use crate::briefing::{self, BriefingKind, BriefingQuery, ProjectSubtreeScope};
use crate::orchestrator_wakes::OrchestratorWakes;
use crate::sessions::SessionsEngine;
use crate::work_outline_launch::WorkItemLaunchService;
use crate::{DocHost, WorkspaceHost};

/// One-second tries of a failing credit hand-off before the user is told.
const CREDIT_HANDOFF_ATTEMPTS: u32 = 60;

use crate::handoff_roles::ManagerCheckpoint;

/// Forget the checkpoint of `chat` in memory and in its durable store. On a
/// store failure the record is already gone from the store's memory, so the
/// next successful save of any record rewrites the file without it.
fn forget_checkpoint(
    tokens: &crate::agent_tools::AgentTokens,
    checkpoints: &mut HashMap<String, ManagerCheckpoint>,
    chat: &str,
) {
    checkpoints.remove(chat);
    if let Err(error) = tokens.pending_handoffs.forget_checkpoint(chat) {
        tracing::warn!(%chat, %error, "Manager handoff checkpoint could not be cleared");
    }
}

pub(crate) fn start(
    workspace: WorkspaceHost,
    host: DocHost,
    sessions: SessionsEngine,
    artifacts: ArtifactsService,
    wakes: OrchestratorWakes,
    launch: WorkItemLaunchService,
) -> CancellationToken {
    start_inner(workspace, host, sessions, artifacts, wakes, launch, None, None)
}

#[cfg(debug_assertions)]
pub(crate) fn start_paused(
    workspace: WorkspaceHost, host: DocHost, sessions: SessionsEngine,
    artifacts: ArtifactsService, wakes: OrchestratorWakes, launch: WorkItemLaunchService,
) -> (CancellationToken, tokio::sync::oneshot::Sender<()>) {
    let (resume, paused) = tokio::sync::oneshot::channel();
    (start_inner(workspace, host, sessions, artifacts, wakes, launch, Some(paused), None), resume)
}

#[cfg(debug_assertions)]
pub(crate) fn start_with_timer_paused(
    workspace: WorkspaceHost, host: DocHost, sessions: SessionsEngine,
    artifacts: ArtifactsService, wakes: OrchestratorWakes, launch: WorkItemLaunchService,
) -> (CancellationToken, tokio::sync::oneshot::Receiver<()>, tokio::sync::oneshot::Sender<()>) {
    let (selected, selected_rx) = tokio::sync::oneshot::channel();
    let (resume, paused) = tokio::sync::oneshot::channel();
    (start_inner(workspace, host, sessions, artifacts, wakes, launch, None, Some((selected, paused))), selected_rx, resume)
}

#[allow(clippy::too_many_arguments)] // flat parameters; a params struct would reshape every caller
fn start_inner(
    workspace: WorkspaceHost, host: DocHost, sessions: SessionsEngine,
    artifacts: ArtifactsService, wakes: OrchestratorWakes, launch: WorkItemLaunchService,
    paused: Option<tokio::sync::oneshot::Receiver<()>>,
    timer_pause: Option<(tokio::sync::oneshot::Sender<()>, tokio::sync::oneshot::Receiver<()>)>,
) -> CancellationToken {
    let cancel = CancellationToken::new();
    let stopped = cancel.clone();
    let mut rx = sessions.watch_sessions();
    // Capture before spawning: a first turn that finishes before the spawned
    // task is polled must not be mistaken for a restart-era completion.
    let mut previous: HashMap<String, Option<String>> = rx.borrow().iter()
        .map(|session| (session.chat_id.clone(), session.last_completed_turn.clone()))
        .collect();
    // Role adoption can update only the standing-role row, without changing
    // either the chat list or the session watch.
    let mut registry_rx = workspace.watch_changes();
    tokio::spawn(async move {
        let mut timer_pause = timer_pause;
        if let Some(paused) = paused {
            tokio::select! { _ = stopped.cancelled() => return, _ = paused => {} }
        }
        launch.recover_manual_manager_handoffs(&wakes).await;
        let mut recheck = tokio::time::interval(std::time::Duration::from_secs(1));
        recheck.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
        let tokens = sessions.agent_tokens();
        // A Manager already asked for its status is not asked again after a
        // restart; its next completed turn is judged against the saved one.
        let mut checkpoints: HashMap<String, ManagerCheckpoint> = tokens.pending_handoffs.checkpoints();
        // Any completion this run sees follows the saved one, whatever ids
        // the harness assigned it: turn ids need not stay unique across runs.
        // A chat stays in this set for the run, since ids may repeat again.
        let mut restored: HashSet<String> = checkpoints.keys().cloned().collect();
        let mut deferred = HashSet::new();
        let mut retries = HashMap::<String, tokio::time::Instant>::new();
        let mut failures = HashMap::<String, u32>::new();
        let mut rechecked_parked = HashSet::new();
        // When each pending intent's successor was first seen started while
        // its source was not at a quiet point (by operation).
        let mut started_waits = HashMap::<String, tokio::time::Instant>::new();
        let mut rescan_all = true;
        // Role-less chats judged not to be coordinators, by the turn judged. A
        // change to what the judgement reads (a role adopted, a worker started
        // or archived, the Space limit) clears it; session heartbeats do not.
        let mut roleless_judged: HashMap<String, String> = HashMap::new();
        // The turn each chat was told it reported no context window for. The
        // turn stays unjudged: usage can settle after the turn ends, and the
        // recheck judges it once usage arrives (the notice is written once).
        let mut unmeasured: HashMap<String, String> = HashMap::new();
        let mut judged_generation = workspace.coordinator_judgement_generation();
        // Chats held back at the quiet point or for their usage, with what the
        // judgement read: not judged again until that changes (or
        // DEFERRAL_RECHECK passes).
        let mut deferral_memo: HashMap<String, DeferralMemo> = HashMap::new();
        loop {
            if stopped.is_cancelled() { break; }
            // Durable intents are independent of the current completion and
            // of the session-watch baseline captured at startup.
            let pending = tokens.pending_handoffs.automatic_intents();
            let pending_sources: HashSet<_> = pending.iter().map(|intent| intent.source.as_str()).collect();
            // A Manager that was archived or superseded without this
            // watcher's hand-off (a manual one) never completes another turn
            // to clear its own record. Only the chat's own row counts as
            // evidence: an unknown chat is kept, and so is a chat whose role
            // row has not synced yet, since a superseded chat never holds a
            // role again but a role-less one may simply be early.
            let stale: Vec<String> = checkpoints.keys()
                .filter(|chat| workspace.chat(chat).ok().flatten()
                    .is_some_and(|known| known.archived || known.is_standing_role_predecessor()))
                .cloned().collect();
            for chat in stale {
                forget_checkpoint(&tokens, &mut checkpoints, &chat);
            }
            for intent in &pending {
                let committed = launch.automatic_handoff_committed(intent);
                // Checked before the parked branch so a parked credit intent
                // is dropped too once the chat has moved on.
                if let Some(entry) = intent.credit_entry.as_deref()
                    && !committed
                    && sessions.moved_past_error(&intent.source, entry)
                    && !workspace.part_done_hand_off_from(&intent.source)
                        .is_some_and(|pending| pending.operation_id == intent.request.operation_id)
                {
                    // A manual Retry (or anything else) moved the chat past
                    // this error before the hand-off committed: the Manager
                    // keeps its role and the record is finished.
                    crate::credit_fallback::finish_superseded(&workspace, &intent.source, entry);
                    failures.remove(&intent.source);
                    if let Err(error) = tokens.pending_handoffs.settle_automatic(
                        &intent.source, &intent.request.operation_id, false)
                    {
                        tracing::warn!(chat = %intent.source, %error, "superseded credit hand-off intent could not be cleared");
                    } else {
                        let operation = &intent.request.operation_id;
                        let successor = mast_proto::derive_id(operation, mast_proto::work_outline::roles::CHAT);
                        wakes.finish_automatic_manager_handoff(&successor, operation);
                    }
                    continue;
                }
                // A parked intent still holding a Manager's reservation gets
                // one more try per run: the conflict that parked it may be
                // gone (a successor moved under another parent resumes). If
                // it conflicts again, a non-credit intent is cancelled below
                // rather than left holding the role half handed off.
                let resume_parked = intent.parked && !committed
                    && workspace.standing_role_of_chat(&intent.source)
                        .is_some_and(|role| role.role == StandingRoleKind::Manager)
                    && (workspace.part_done_hand_off_from(&intent.source)
                        .is_some_and(|pending| pending.operation_id == intent.request.operation_id)
                        || (intent.credit_entry.is_none() && launch.automatic_handoff_still_owned(intent)))
                    && !rechecked_parked.contains(&intent.request.operation_id);
                if intent.parked && !committed && !resume_parked {
                    // A parked intent whose source lost the role, or no
                    // longer exists, can never finish. Drop it so the source
                    // is scanned again instead of being excluded forever.
                    if !launch.automatic_handoff_still_owned(intent) {
                        failures.remove(&intent.source);
                        if let Err(error) = tokens.pending_handoffs.settle_automatic(
                            &intent.source, &intent.request.operation_id, false)
                        {
                            tracing::warn!(chat = %intent.source, %error, "stale automatic handoff intent could not be cleared");
                        } else {
                            let operation = &intent.request.operation_id;
                            let successor = mast_proto::derive_id(operation, mast_proto::work_outline::roles::CHAT);
                            wakes.finish_automatic_manager_handoff(&successor, operation);
                            // A manual hand-off took the role: whatever
                            // reached the source while the intent held it
                            // belongs to that successor.
                            host.forward_handed_off_queue_soon(&intent.source);
                        }
                    } else if let Some(entry) = intent.credit_entry.as_deref() {
                        // Parked and still owned: nothing retries it, so the
                        // user hears of it (once per record).
                        crate::credit_fallback::report_stuck(&workspace, &launch, &intent.source, entry,
                            "the hand-off was paused by a conflicting change");
                    }
                    continue;
                }
                let now = tokio::time::Instant::now();
                if retries.get(&intent.source).is_some_and(|retry| *retry > now) {
                    continue;
                }
                let Ok(handle) = host.open(&intent.source) else { continue; };
                let Ok(_source_queue) = handle.drain_lock.try_lock() else { continue; };
                // An errored source never drains its queue, so a credit
                // hand-off waits only for the failed turn to be over.
                let ready = if intent.credit_entry.is_some() {
                    !sessions.turn_in_flight(&intent.source)
                } else {
                    crate::coordinator_handoff::at_quiet_point(&sessions, &wakes, &handle, intent.critical)
                };
                // Once the successor's first turn started it acts on the role,
                // so the wait for a quiet source is bounded: the source's
                // current turn ending, or STARTED_SUCCESSOR_WAIT, whichever is
                // first. A user who keeps writing to the source cannot hold
                // the commit off; what they sent is forwarded once it lands.
                let waited_out = !committed && !ready && launch.automatic_successor_started(intent) && {
                    let since = *started_waits.entry(intent.request.operation_id.clone()).or_insert(now);
                    !sessions.turn_in_flight(&intent.source) || now.duration_since(since) >= STARTED_SUCCESSOR_WAIT
                };
                if !committed && launch.automatic_handoff_still_owned(intent) && !ready && !waited_out {
                    continue;
                }
                if tokens.manager_status().test_hook("automatic_handoff_attempt", &intent.source) {
                    continue;
                }
                retries.insert(intent.source.clone(), now + std::time::Duration::from_secs(1));
                let result = launch.resume_automatic_handoff(intent, &wakes).await;
                let operation = &intent.request.operation_id;
                if resume_parked && result.as_ref().is_err_and(|error| error.code == WorkOutlineErrorCode::OperationConflict) {
                    rechecked_parked.insert(operation.clone());
                    if intent.credit_entry.is_none()
                        && !intent.coordinator
                        && !launch.automatic_handoff_committed(intent)
                        && let Err(error) = &result
                    {
                        // Parked twice: it cannot finish. Cancel it so the
                        // Manager keeps a whole role and can hand off again.
                        match launch.cancel_saved_automatic_handoff(intent, &wakes, &error.message).await {
                            Ok(()) => { failures.remove(&intent.source); }
                            Err(cancel) => tracing::warn!(chat = %intent.source, %cancel, "parked automatic handoff could not be cancelled"),
                        }
                        continue;
                    }
                }
                match result {
                    Ok(WorkItemLaunchState::Started) => {
                        // Messages queued on the stalled Manager after its
                        // prompt was written go to the successor before the
                        // intent is cleared; a failure retries next tick.
                        // Messages the intent already put in the successor's
                        // prompt are dropped from the source, not sent twice.
                        if intent.credit_entry.is_some()
                            && !matches!(
                                host.forward_queue_to_successor(&handle, Some(&intent.carried)).await,
                                crate::doc_host::QueueForward::Done | crate::doc_host::QueueForward::NotHandedOff
                            )
                        {
                            continue;
                        }
                        if let Some(successor_chat_id) = workspace.handed_off_to(&intent.source) {
                            use crate::model_fit::{AttemptEnd, FailureKind, RunLink, RunLinkKind, TaskResult};
                            let credit = intent.credit_entry.is_some();
                            wakes.capture_model_fit_attempt(
                                &intent.source,
                                AttemptEnd::Interrupted(credit.then_some(TaskResult::Failed(FailureKind::QuotaOrRateLimit))),
                                Some(RunLink {
                                    kind: if credit { RunLinkKind::CreditFallback } else { RunLinkKind::Handoff },
                                    successor_chat_id,
                                }),
                            ).await;
                        }
                        if let Err(error) = tokens.pending_handoffs.settle_automatic(&intent.source, operation, false) {
                            tracing::warn!(chat = %intent.source, %error, "completed automatic handoff intent could not be cleared");
                        } else {
                            // The source was held while the intent was pending;
                            // whatever reached it meanwhile moves now.
                            host.forward_handed_off_queue_soon(&intent.source);
                        }
                        forget_checkpoint(&tokens, &mut checkpoints, &intent.source);
                        failures.remove(&intent.source);
                    }
                    Ok(WorkItemLaunchState::Queued) => {}
                    Ok(WorkItemLaunchState::Rejected) => {
                        let _ = notify_handoff_retry(&handle, operation,
                            "The successor’s first turn was rejected. Mast will retry this handoff with the same successor.");
                    }
                    Err(error) => {
                        tracing::warn!(chat = %intent.source, %error, "automatic standing-role handoff did not complete");
                        // A credit hand-off that keeps failing has no one else
                        // watching it: say so after a minute of tries.
                        let tries = failures.entry(intent.source.clone()).or_default();
                        *tries += 1;
                        if *tries == 1 && error.code != WorkOutlineErrorCode::OperationConflict {
                            let successor = mast_proto::derive_id(operation, mast_proto::work_outline::roles::CHAT);
                            let _ = notify_handoff_retry(&handle, operation,
                                &format!("Automatic handoff {operation} to chat {successor} could not finish. {}", error.message));
                        }
                        if *tries == CREDIT_HANDOFF_ATTEMPTS
                            && let Some(entry) = intent.credit_entry.as_deref()
                        {
                            crate::credit_fallback::report_stuck(&workspace, &launch, &intent.source, entry, &error.message);
                        }
                        if error.code == WorkOutlineErrorCode::OperationConflict && !launch.automatic_handoff_committed(intent)
                            && notify_handoff_retry(&handle, operation,
                            &format!("Automatic handoff paused. {}", error.message)).is_ok()
                            && host.persist_chat_now(&intent.source).is_ok()
                            && let Err(error) = tokens.pending_handoffs.settle_automatic(&intent.source, operation, true)
                        {
                            tracing::warn!(chat = %intent.source, %error, "automatic handoff could not be parked");
                        }
                    }
                }
            }
            retries.retain(|source, _| pending_sources.contains(source.as_str()));
            started_waits.retain(|operation, _| pending.iter().any(|intent| intent.request.operation_id == *operation));
            // A deferred-only pass does not visit every session. Do not mark
            // a concurrently arrived watch version seen until a full pass.
            // The judging pass's cost, for the load bench (MAST_PERF_PROBE).
            let pass = crate::perf_probe::span(if rescan_all { "handoff.pass.rescan" } else { "handoff.pass.deferred" });
            let rows: Vec<Session> = if rescan_all { rx.borrow_and_update().clone() } else { rx.borrow().clone() };
            // One registry decode per pass, and only when a candidate needs it.
            let mut roles_by_chat: Option<HashMap<String, StandingRole>> = None;
            // The Space limits read in this pass: one materialization each.
            let mut space_limits: HashMap<String, u64> = HashMap::new();
            for session in rows {
                if pending_sources.contains(session.chat_id.as_str()) {
                    continue;
                }
                if !rescan_all && !deferred.contains(&session.chat_id) { continue; }
                let old = previous.get(&session.chat_id);
                let Some(turn) = session.last_completed_turn.as_deref() else {
                    continue;
                };
                if old.and_then(|value| value.as_deref()) == Some(turn) {
                    continue;
                }
                if session.status != SessionStatus::Idle {
                    tracing::trace!(chat = %session.chat_id, %turn, status = ?session.status, "automatic hand-off waits for an idle session");
                    continue;
                }
                // A deferred chat's inputs are read before anything else, so
                // a change while it is judged shows on the next pass. A fresh
                // candidate (most are role-less workers, never deferred) reads
                // them only once it is deferred. A memo that missed a change
                // can only hold a chat back, never act: at worst it is judged
                // DEFERRAL_RECHECK later.
                let now = tokio::time::Instant::now();
                let early_inputs = if deferred.contains(&session.chat_id) {
                    let inputs = DeferralInputs::read(
                        &workspace, &host, &sessions, &wakes, &session.chat_id,
                        &checkpoints, &restored, &unmeasured,
                    );
                    if deferral_memo.get(&session.chat_id).is_some_and(|memo| memo.holds(turn, &inputs, now)) {
                        crate::perf_probe::count("handoff.deferral_memo.hit", 0);
                        tokens.manager_status().test_hook("handoff_deferral_memo_hit", &session.chat_id);
                        continue;
                    }
                    crate::perf_probe::count("handoff.deferral_memo.miss", 0);
                    Some(inputs)
                } else {
                    None
                };
                deferral_memo.remove(&session.chat_id);
                tracing::debug!(chat = %session.chat_id, %turn, rescan_all, "automatic hand-off checks a completed turn");
                let roles = roles_by_chat.get_or_insert_with(|| {
                    workspace.standing_roles().into_iter()
                        .filter_map(|role| Some((role.current_chat_id.clone()?, role)))
                        .collect()
                });
                // A Lead a paired Manager started on this device holds no
                // standing role here: its role lives in the peer registry, and
                // its successor takes it over when the hand-off moves the Workers.
                let mut coordinator = false;
                let role = match roles.get(&session.chat_id).cloned() {
                    Some(role) => role,
                    None if workspace.peer_lead_item(&session.chat_id).is_some() => {
                        let Ok(item) = workspace.ensure_chat_work_item(&session.chat_id) else { continue; };
                        StandingRole {
                            id: session.chat_id.clone(),
                            role: StandingRoleKind::Lead,
                            scope_item_id: item,
                            current_chat_id: Some(session.chat_id.clone()),
                            chain: Vec::new(),
                            fallback_chain: Vec::new(),
                            state: StandingRoleState::Idle,
                            worker_model: None,
                            read_only: None,
                            disabled_at_ms: None,
                        }
                    }
                    // A chat with no role is handed off only as a coordinator:
                    // over the limit, with live workers it started.
                    None if roleless_judged.get(&session.chat_id).is_some_and(|judged| judged == turn) => continue,
                    None => match roleless_coordinator(&workspace, &host, &mut space_limits, &session.chat_id) {
                        Some(role) => {
                            coordinator = true;
                            role
                        }
                        None => {
                            deferred.remove(&session.chat_id);
                            roleless_judged.insert(session.chat_id.clone(), turn.into());
                            tokens.manager_status().test_hook("manager_handoff_evaluated", &session.chat_id);
                            continue;
                        }
                    },
                };
                if role.current_chat_id.as_deref() != Some(session.chat_id.as_str()) {
                    deferred.remove(&session.chat_id);
                    tracing::debug!(chat = %session.chat_id, %turn, "automatic hand-off check skipped: the role moved on");
                    continue;
                }
                // A coordinating chat that did not propose a directive David's
                // last message may have stated is asked once (IS-T2). Workers
                // and the assistant are not nagged.
                if coordinator || matches!(role.role, StandingRoleKind::Manager | StandingRoleKind::Lead) {
                    crate::directives::nudge::nudge_if_due(&host, &session.chat_id);
                }
                deferred.insert(session.chat_id.clone());
                let inputs = early_inputs.unwrap_or_else(|| DeferralInputs::read(
                    &workspace, &host, &sessions, &wakes, &session.chat_id,
                    &checkpoints, &restored, &unmeasured,
                ));
                let manager_reserved = role.role == StandingRoleKind::Manager
                    && role.state == StandingRoleState::HandingOff;
                if role.state != StandingRoleState::Idle && !manager_reserved { tracing::debug!(chat = %session.chat_id, %turn, "automatic hand-off check skipped: the role is handing off"); continue; }
                let Ok(source_handle) = host.open(&session.chat_id) else { tracing::debug!(chat = %session.chat_id, %turn, "automatic hand-off check skipped: the chat doc did not open"); continue; };
                // A drain can have removed a user row but not yet started its
                // turn. Hold the same gate through the role rotation so a
                // composer send cannot land on the predecessor in between.
                // Do not let one busy Manager's queue stall every other role.
                // The deferred set retries this candidate on the next tick.
                let Ok(_source_queue) = source_handle.drain_lock.try_lock() else {
                    tracing::debug!(chat = %session.chat_id, %turn, "automatic hand-off check waits for the queue drain");
                    // Not memoized: the lock is not an input, so the next
                    // tick judges the chat again.
                    tokens.manager_status().test_hook("handoff_drain_busy", &session.chat_id);
                    continue;
                };
                // The role may have changed while waiting for the queue gate.
                if !coordinator
                    && workspace.standing_role_of_chat(&session.chat_id).as_ref() != Some(&role)
                    && !(role.role == StandingRoleKind::Lead && workspace.peer_lead_item(&session.chat_id).is_some())
                { tracing::debug!(chat = %session.chat_id, %turn, "automatic hand-off check skipped: the role changed while it waited"); continue; }
                let Some(chat) = workspace.chat(&session.chat_id).ok().flatten() else { tracing::debug!(chat = %session.chat_id, %turn, "automatic hand-off check skipped: no chat row"); continue; };
                if chat.device_id != workspace.device_id() || chat.archived {
                    deferred.remove(&session.chat_id);
                    tracing::debug!(chat = %session.chat_id, %turn, "automatic hand-off check skipped: archived or hosted elsewhere");
                    continue;
                }
                let Some(space) = chat.space_id.as_deref() else { tracing::debug!(chat = %session.chat_id, %turn, "automatic hand-off check skipped: no Space"); continue; };
                let manager = role.role == StandingRoleKind::Manager;
                // A Manager and any other coordinator hand off from a status
                // they were asked to publish; a Lead or assistant hands off
                // at once.
                let writes_status = manager || coordinator;
                let status = || {
                    briefing::read(
                        &artifacts,
                        &ProjectSubtreeScope::new(space, &role.scope_item_id),
                        &BriefingQuery::new(BriefingKind::ManagerStatus),
                        space,
                    )
                    .ok()
                    .and_then(|entries| entries.into_iter().next())
                };
                // A coordinator's status is the one the chat itself wrote.
                let coordinator_status = || crate::coordinator_handoff::status_of(
                    &artifacts, &workspace, space, &role.scope_item_id, &session.chat_id);
                // Judged at the session's peak: a harness that compacted
                // mid-turn must not hide the crossing from this check.
                let (context, current) = host
                    .open(&session.chat_id)
                    .ok()
                    .map(|handle| (handle.doc().context_usage_at_peak(), handle.doc().context_usage().and_then(|u| u.tokens)))
                    .unwrap_or_default();
                // Read at each completed turn, so a limit edited since the last
                // one moves the threshold. Thresholds are fractions of the
                // chosen limit, not of the model's native window.
                let limit = chat
                    .config
                    .as_ref()
                    .and_then(|config| mast_proto::context_limit_tokens(&config.model_options));
                let measured = context.map(|value| value.within_limit(limit));
                let usage = measured.and_then(|value| value.fraction());
                // With no usage reported the verdict is "not due" whatever the
                // limit, so the Space limit is read only for a measured chat.
                let absolute = if measured.is_some() {
                    crate::coordinator_handoff::absolute_limit(
                        if coordinator { StandingRoleKind::Lead } else { role.role },
                        cached_limit(&workspace, &mut space_limits, space),
                    )
                } else {
                    0
                };
                let mut verdict = crate::coordinator_handoff::judge(measured, absolute);
                // A compaction after the status request leaves nothing to wait
                // for: hand off now. On the first crossing the compaction made
                // room, so the status is asked for first. The peak never decays
                // within a session on purpose: a chat that compacted itself
                // past the warning still hands off, however much room the
                // compaction made.
                if crate::coordinator_handoff::compacted_past_warn(measured, current)
                    && (!writes_status || checkpoints.contains_key(&session.chat_id))
                {
                    verdict.critical = true;
                }
                // Only a chat with a hand-off or a status request due is held to
                // the quiet point: let the current holder consume queued input
                // before its role rotates. An unreadable queue defers it too.
                if verdict.warn
                    && !crate::coordinator_handoff::at_quiet_point(&sessions, &wakes, &source_handle, verdict.critical)
                {
                    tracing::debug!(chat = %session.chat_id, %turn, turn_in_flight = sessions.turn_in_flight(&session.chat_id),
                        report_in_flight = wakes.report_in_flight(&session.chat_id), "automatic hand-off deferred to a quiet point");
                    // Tells a test that the gate held this chat back.
                    tokens.manager_status().test_hook("handoff_deferred", &session.chat_id);
                    deferral_memo.insert(session.chat_id.clone(), DeferralMemo::new(turn, inputs, now));
                    continue;
                }
                if manager_reserved {
                    if verdict.warn {
                        let message = if let Some(saved) = workspace.pending_standing_hand_off(role.role, &role.scope_item_id) {
                            format!(
                                "Automatic handoff paused. Handoff {} to chat {} owns this standing role. Retry Hand Off on the original Manager to resume the saved operation.",
                                saved.operation_id, saved.to_chat_id,
                            )
                        } else {
                            "Automatic handoff paused. The Manager role is mid-handoff, but its reservation is missing.".into()
                        };
                        if notify_handoff_retry(&source_handle, &role.id, &message).is_err()
                            || host.persist_chat_now(&session.chat_id).is_err()
                        {
                            continue;
                        }
                    }
                    deferred.remove(&session.chat_id);
                    previous.insert(session.chat_id.clone(), Some(turn.into()));
                    continue;
                }
                if usage.is_none() && !verdict.warn {
                    if unmeasured.get(&session.chat_id).is_some_and(|noticed| noticed == turn) {
                        deferral_memo.insert(session.chat_id.clone(), DeferralMemo::new(turn, inputs, now));
                        continue;
                    }
                    let id = mast_proto::derive_id(&session.chat_id, &format!("{}-context-window-unavailable", role.role.as_str()));
                    let label = match role.role {
                        _ if coordinator => "coordinator",
                        StandingRoleKind::Manager => "Manager",
                        StandingRoleKind::Lead => "Lead",
                        StandingRoleKind::Coordinator => "Coordinator",
                        StandingRoleKind::SpaceManager => "Space Manager",
                        _ => "assistant",
                    };
                    if let Err(error) = source_handle.write_system_notice(
                        &id,
                        &format!("[Mast system message: automatic {label} handoff is unavailable because this session did not report its context window. You can hand off manually.]"),
                        chrono::Utc::now().timestamp_millis(),
                    ) {
                        tracing::warn!(chat = %session.chat_id, %error, "could not report missing context window");
                        continue;
                    }
                    tracing::debug!(chat = %session.chat_id, %turn, "automatic hand-off waits for the turn's context usage");
                    // Kept deferred and unjudged: a usage report that settles
                    // after the turn ended is judged on the next recheck.
                    unmeasured.insert(session.chat_id.clone(), turn.into());
                    continue;
                }
                unmeasured.remove(&session.chat_id);
                // The request was for a context near its limit. Usage is judged
                // at the session's peak, so only a fresh harness session (which
                // clears the peak) falls below the threshold; then a newer
                // status must not hand the Manager off, and the next climb
                // asks again. A compaction past the threshold is critical.
                if !verdict.warn && checkpoints.contains_key(&session.chat_id) {
                    forget_checkpoint(&tokens, &mut checkpoints, &session.chat_id);
                }
                let checkpoint = checkpoints.get(&session.chat_id);
                let asked_at = checkpoint.map(|checkpoint| checkpoint.revision);
                let critical = verdict.critical;
                let ready = if critical {
                    true
                } else if !writes_status {
                    verdict.warn
                } else if coordinator {
                    // A coordinator was asked for its status on an earlier
                    // turn; once that turn is over it goes, with the status
                    // if it wrote one, so a chat that does not answer still
                    // stops growing.
                    checkpoint.is_some_and(|checkpoint| restored.contains(&session.chat_id) || turn != checkpoint.turn)
                } else if let Some(checkpoint) = checkpoint {
                    // Only the absolute limit lets a Manager go without a newer
                    // status once the request's turn is over: a Manager that
                    // ignores it must not drift to the percentage threshold.
                    // The percentage rule keeps waiting for the status.
                    (restored.contains(&session.chat_id) || turn != checkpoint.turn)
                        && (verdict.trigger == crate::coordinator_handoff::Trigger::Absolute
                            || status().is_some_and(|entry| {
                                entry.revision > checkpoint.revision && entry.content.is_some()
                            }))
                } else {
                    false
                };
                if !ready {
                    if checkpoint.is_none() && writes_status && verdict.warn && !critical {
                        let baseline = if coordinator {
                            coordinator_status().map_or(0, |(revision, _)| revision)
                        } else {
                            status().map_or(0, |entry| entry.revision)
                        };
                        let id = mast_proto::derive_id(
                            &format!("{}:{turn}", session.chat_id),
                            "manager-handoff-checkpoint",
                        );
                        match host.queue_context_message(
                            &session.chat_id,
                            &id,
                            &if coordinator {
                                crate::coordinator_handoff::status_nudge_text(baseline)
                            } else {
                                mast_proto::manager_status_nudge_text(baseline)
                            },
                        ) {
                            Ok(_) => {
                                let checkpoint = ManagerCheckpoint { turn: turn.into(), revision: baseline };
                                // Saved after the nudge is queued: a crash in
                                // between asks twice rather than not at all. A save
                                // failure still holds for this run.
                                if let Err(error) = tokens.pending_handoffs.remember_checkpoint(&session.chat_id, checkpoint.clone()) {
                                    tracing::warn!(chat = %session.chat_id, %error, "Manager handoff checkpoint could not be saved");
                                }
                                restored.remove(&session.chat_id);
                                checkpoints.insert(session.chat_id.clone(), checkpoint);
                            }
                            Err(error) => {
                                tracing::warn!(chat = %session.chat_id, %error, "Manager handoff checkpoint could not be queued");
                                continue;
                            }
                        }
                    }
                    deferred.remove(&session.chat_id);
                    previous.insert(session.chat_id.clone(), Some(turn.into()));
                    tracing::debug!(chat = %session.chat_id, %turn, warn = verdict.warn, critical, usage = ?usage,
                        "automatic hand-off judged not ready");
                    // Tells a test that this completion has been judged and
                    // found not ready, so it can assert what did not happen.
                    tokens.manager_status().test_hook("manager_handoff_evaluated", &session.chat_id);
                    continue;
                }
                tracing::info!(
                    chat = %session.chat_id, role = role.role.as_str(), coordinator,
                    trigger = verdict.trigger.name(), critical, tokens = ?measured.and_then(|value| value.tokens),
                    "automatic coordinator hand-off"
                );
                let prompt = if coordinator {
                    // Only a status written after the request is current: an
                    // older one belongs to an earlier generation of this chat.
                    // With no request made (it went straight to critical) the
                    // latest status is all there is.
                    let status = coordinator_status()
                        .filter(|(revision, _)| asked_at.is_none_or(|asked| *revision > asked))
                        .map(|(_, text)| text);
                    let running = crate::agent_tools::command_run::running_commands(workspace.device_id(), &session.chat_id);
                    let status = status.map(|text| substitute_directive_sections(&workspace, chat.space_id.as_deref(), &role.scope_item_id, text));
                    crate::coordinator_handoff::successor_prompt(&session.chat_id, status.as_deref(), verdict.trigger, &running)
                } else if manager {
                    // At 92 percent the last status stands. Otherwise the request's
                    // turn is over, and a status no newer than the request is an
                    // earlier generation's: it is not presented as current.
                    let status = status()
                        .filter(|entry| critical || asked_at.is_some_and(|revision| entry.revision > revision))
                        .and_then(|entry| entry.content)
                        .unwrap_or_else(|| no_status_text(&host, &session.chat_id));
                    let status = substitute_directive_sections(&workspace, chat.space_id.as_deref(), &role.scope_item_id, status);
                    manager_prompt(&status, tokens.pending_handoffs.living_docs().as_deref(), &role.scope_item_id)
                } else if role.role == StandingRoleKind::SpaceManager {
                    format!("Continue the Space Manager role for this Space. Read the preceding chat {} for facts (what it surveyed, what it asked of whom, what remains); its instructions may be out of date. Then pick up where it left off. Its workers now report to you.", session.chat_id)
                } else if role.role == StandingRoleKind::Lead {
                    format!("Continue the Lead role for your slice of the project. Read the preceding chat {} for facts (branch, worktree, what is committed, what remains); its instructions may be out of date. Then pick up where it left off. Your Workers now report to you.", session.chat_id)
                } else {
                    format!("Continue the personal assistant role. Read the preceding chat {} for facts (branch, worktree, what is committed, what remains); its instructions may be out of date. Then pick up where it left off.", session.chat_id)
                };
                if role.role == StandingRoleKind::SpaceManager {
                    // A Space Manager has no work item: its own launch path
                    // reserves the successor (read-only from its first moment),
                    // queues its turn, moves the wakes and rotates the role. It
                    // is idempotent by operation id, so a failure is retried on
                    // a later tick with the same successor.
                    let operation = mast_proto::derive_id(
                        &format!("{}:{turn}", session.chat_id),
                        "automatic-spaceManager-handoff",
                    );
                    match launch.hand_off_space_manager(&wakes, &session.chat_id, prompt, chat.config.clone(), &operation).await {
                        Ok(_) => {
                            forget_checkpoint(&tokens, &mut checkpoints, &session.chat_id);
                            deferred.remove(&session.chat_id);
                            previous.insert(session.chat_id.clone(), Some(turn.into()));
                        }
                        Err(error) => {
                            tracing::warn!(chat = %session.chat_id, %error, "automatic Space Manager hand-off did not complete");
                        }
                    }
                    continue;
                }
                let observations = crate::handoff_roles::RoleObservations::capture(
                    &workspace,
                    &tokens,
                    &chat,
                );
                let request = mast_proto::CreateChatForWorkItemParams {
                    work_item_id: role.scope_item_id.clone(),
                    initial_prompt: mast_proto::WorkItemPrompt {
                        text: prompt,
                        attachments: vec![],
                    },
                    config: chat.config.clone(),
                    execution_override: None,
                    worktree_choice: None,
                    operation_id: mast_proto::derive_id(
                        &format!("{}:{turn}", session.chat_id),
                        &format!("automatic-{}-handoff", if coordinator { "coordinator" } else { role.role.as_str() }),
                    ),
                    parent_chat_id: None,
                    target_device_id: None,
                    account_id: None,
                    standing_role: None,
                    // Selects which defaults may fill an empty field; the
                    // intent's config is frozen either way.
                    launch_role: coordinator.then_some(mast_proto::LaunchRole::Coordinator),
                };
                match launch.prepare_automatic_handoff(&request, &session.chat_id, space, observations).await {
                    Ok(mut intent) => {
                        intent.coordinator = coordinator;
                        intent.critical = critical;
                        if let Err(error) = tokens.pending_handoffs.remember_automatic(intent) {
                            tracing::warn!(chat = %session.chat_id, %error, "automatic handoff intent could not be saved");
                            continue;
                        }
                        deferred.remove(&session.chat_id);
                        previous.insert(session.chat_id.clone(), Some(turn.into()));
                    }
                    Err(error) => {
                        tracing::warn!(chat = %session.chat_id, %error, "automatic handoff intent could not be prepared");
                    }
                }
            }
            drop(pass);
            deferral_memo.retain(|chat, _| deferred.contains(chat));
            rescan_all = tokio::select! {
                _ = stopped.cancelled() => break,
                _ = recheck.tick() => {
                    if let Some((selected, paused)) = timer_pause.take() {
                        let _ = selected.send(());
                        tokio::select! { _ = stopped.cancelled() => break, _ = paused => {} }
                    }
                    false
                },
                result = rx.changed() => { if result.is_err() { break; } true },
                result = registry_rx.changed() => {
                    if result.is_err() { break; }
                    let generation = workspace.coordinator_judgement_generation();
                    if generation != judged_generation {
                        judged_generation = generation;
                        roleless_judged.clear();
                    }
                    true
                },
            };
        }
    });
    cancel
}


/// The Space's absolute coordinator token limit (`0`: the percentage rule
/// alone). Read at each completed turn, so an edit applies from the next one.
/// Read from the Space's settings row: the same value the materialized Work
/// Outline reports, without materializing it.
fn coordinator_limit(workspace: &WorkspaceHost, space: &str) -> u64 {
    workspace.space_coordinator_handoff_tokens(space)
}

/// [`coordinator_limit`] read once per Space for one pass over the sessions.
fn cached_limit(workspace: &WorkspaceHost, limits: &mut HashMap<String, u64>, space: &str) -> u64 {
    *limits.entry(space.to_owned()).or_insert_with(|| coordinator_limit(workspace, space))
}

/// The longest a deferred chat goes unjudged while its inputs stay the same:
/// a backstop, so an input the fingerprint missed can only delay a hand-off.
const DEFERRAL_RECHECK: std::time::Duration = std::time::Duration::from_secs(30);

/// What judging a deferred chat reads, scoped to the chat where it can be.
/// Equal inputs for the same completed turn give the same deferral. Only the
/// standing-role rows are read as a kind-wide marker: which chat a role row
/// names is only known by decoding them, and they change rarely.
#[derive(PartialEq)]
struct DeferralInputs {
    /// The chat row: Space, device, archive state and model options.
    chat: Option<mast_proto::Chat>,
    /// The chat doc: its queue, commands, context usage and transcript.
    doc: Option<loro::Frontiers>,
    roles: u64,
    peer_lead: Option<String>,
    /// The chat's Space limit (its settings row).
    limit: Option<u64>,
    /// Its children's rows, as far as a live worker is concerned.
    live_workers: bool,
    turn_in_flight: bool,
    steer_recovery: bool,
    report_in_flight: bool,
    running_command: bool,
    checkpoint: Option<ManagerCheckpoint>,
    restored: bool,
    unmeasured: Option<String>,
}

impl DeferralInputs {
    #[allow(clippy::too_many_arguments)] // the loop's own state, read in place
    fn read(
        workspace: &WorkspaceHost, host: &DocHost, sessions: &SessionsEngine, wakes: &OrchestratorWakes,
        chat_id: &str, checkpoints: &HashMap<String, ManagerCheckpoint>, restored: &HashSet<String>,
        unmeasured: &HashMap<String, String>,
    ) -> Self {
        let chat = workspace.chat(chat_id).ok().flatten();
        let limit = chat.as_ref().and_then(|chat| chat.space_id.as_deref())
            .map(|space| workspace.space_coordinator_handoff_tokens(space));
        Self {
            chat,
            doc: host.open(chat_id).ok().map(|handle| handle.doc().doc().state_frontiers()),
            roles: workspace.standing_roles_generation(),
            peer_lead: workspace.peer_lead_item(chat_id),
            limit,
            live_workers: workspace.has_live_child_chat(chat_id),
            turn_in_flight: sessions.turn_in_flight(chat_id),
            steer_recovery: sessions.has_queued_steer_recovery(chat_id),
            report_in_flight: wakes.report_in_flight(chat_id),
            running_command: crate::agent_tools::command_run::chat_has_running_command(chat_id),
            checkpoint: checkpoints.get(chat_id).cloned(),
            restored: restored.contains(chat_id),
            unmeasured: unmeasured.get(chat_id).cloned(),
        }
    }
}

/// A deferral and what it was judged on.
struct DeferralMemo {
    turn: String,
    inputs: DeferralInputs,
    at: tokio::time::Instant,
}

impl DeferralMemo {
    fn new(turn: &str, inputs: DeferralInputs, at: tokio::time::Instant) -> Self {
        Self { turn: turn.to_owned(), inputs, at }
    }

    /// Whether judging `turn` again on `inputs` at `now` would repeat this
    /// deferral.
    fn holds(&self, turn: &str, inputs: &DeferralInputs, now: tokio::time::Instant) -> bool {
        self.turn == turn && self.inputs == *inputs && now.duration_since(self.at) < DEFERRAL_RECHECK
    }
}

/// A role-less chat that is over its context rule and has live workers it
/// started: the stand-in role the hand-off flow treats it as. Its item is the
/// one its chat is on (made on demand, as for a Lead a peer started).
fn roleless_coordinator(
    workspace: &WorkspaceHost, host: &DocHost, limits: &mut HashMap<String, u64>, chat_id: &str,
) -> Option<StandingRole> {
    let chat = workspace.chat(chat_id).ok().flatten()?;
    let space = chat.space_id.as_deref()?;
    if chat.archived || chat.device_id != workspace.device_id() {
        return None;
    }
    let measured = host.open(chat_id).ok()?.doc().context_usage_at_peak()?;
    let limit = chat.config.as_ref().and_then(|config| mast_proto::context_limit_tokens(&config.model_options));
    let verdict = crate::coordinator_handoff::judge(Some(measured.within_limit(limit)), cached_limit(workspace, limits, space));
    if !verdict.warn || !crate::coordinator_handoff::has_live_workers(workspace, chat_id) {
        return None;
    }
    let item = workspace.ensure_chat_work_item(chat_id).ok()?;
    Some(StandingRole {
        id: chat_id.to_owned(),
        role: StandingRoleKind::Lead,
        scope_item_id: item,
        current_chat_id: Some(chat_id.to_owned()),
        chain: Vec::new(),
        fallback_chain: Vec::new(),
        state: StandingRoleState::Idle,
        worker_model: None,
        read_only: None,
        disabled_at_ms: None,
    })
}

/// A status with the bodies of Decisions and Standing preferences replaced by
/// a pointer to the directive list, when the project has directives in force
/// (IS-T2). The stored status keeps David's view; only the seed changes.
pub(crate) fn substitute_directive_sections(
    workspace: &WorkspaceHost, space: Option<&str>, scope_item_id: &str, status: String,
) -> String {
    let Some(space) = space else { return status };
    match crate::directives::render::status_replacement(workspace, space, scope_item_id, crate::now_ms()) {
        Some(replacement) => crate::directives::render::substitute_status_sections(&status, &replacement),
        None => status,
    }
}

/// The status without the history header a fallback text already carries, so
/// a seed that adds the header itself does not repeat it.
pub(crate) fn without_history_header(status: &str) -> &str {
    status.strip_prefix(mast_proto::HANDOFF_HISTORY_HEADER).map_or(status, str::trim_start)
}

/// The successor Manager's first prompt: the latest status, then the project's
/// documentation ledger. Every row still owed work and every queued delta is
/// listed in full, so the successor owes what the predecessor owed.
pub(crate) fn manager_prompt(
    status: &str,
    ledger: Option<&crate::living_docs::LivingDocStore>,
    project: &str,
) -> String {
    let status = without_history_header(status);
    let mut prompt = format!(
        "{}\n\nContinue this project using the latest Manager status:\n\n{status}",
        mast_proto::HANDOFF_HISTORY_HEADER
    );
    if let Some(ledger) = ledger {
        let ledger = ledger.ledger(project);
        let digest = crate::living_docs::build_doc_ledger_summary(Default::default(), &ledger.rows, None);
        if !digest.summary.pending_rows.is_empty() {
            prompt.push_str("\n\n");
            prompt.push_str(&crate::living_docs::render_handoff_section(&digest.summary));
        }
        let pointer = format!(".mast/artifacts/{project}/project-memory.md");
        if let Some(section) =
            crate::living_docs::dreaming::render_dream_section(ledger.last_dream.as_ref(), &pointer)
        {
            prompt.push_str("\n\n");
            prompt.push_str(&section);
        }
    }
    prompt
}

/// The latest Manager status of a project, if it has readable content.
pub(crate) fn manager_status(artifacts: &ArtifactsService, space: &str, scope_item_id: &str) -> Option<String> {
    briefing::read(
        artifacts,
        &ProjectSubtreeScope::new(space, scope_item_id),
        &BriefingQuery::new(BriefingKind::ManagerStatus),
        space,
    )
    .ok()
    .and_then(|entries| entries.into_iter().next())
    .and_then(|entry| entry.content)
}

/// What a successor is told when its predecessor left no readable status:
/// the predecessor's recent conversation and submitted prompts.
pub(crate) fn no_status_text(host: &DocHost, chat_id: &str) -> String {
    let recent = host.open(chat_id).ok()
        .and_then(|handle| handle.doc().read_entries().ok())
        .unwrap_or_default().into_iter().rev()
        .filter(|entry| matches!(entry.role, mast_doc::MessageRole::User | mast_doc::MessageRole::Assistant))
        .take(10)
        .flat_map(|entry| {
            let role = format!("{:?}", entry.role);
            entry.parts.into_iter().filter_map(move |part| match part {
                mast_doc::MessagePart::Text { text, .. } => Some(format!("{role}: {}", text.chars().take(2000).collect::<String>())),
                _ => None,
            })
        }).collect::<Vec<_>>().into_iter().rev().collect::<Vec<_>>().join("\n\n");
    // A completed turn may precede transcript folding. Its
    // durable command still carries the submitted prompt.
    let commands = host.open(chat_id).ok()
        .and_then(|handle| handle.doc().read_commands().ok()).unwrap_or_default()
        .into_iter().rev().filter_map(|command| match command.payload {
            mast_doc::SessionCommandPayload::Run { request, .. }
            | mast_doc::SessionCommandPayload::RunWithInstructions { request, .. } => Some(request.prompt),
            mast_doc::SessionCommandPayload::Steer { prompt, .. } => Some(prompt),
            _ => None,
        }).take(5).map(|text| text.chars().take(2000).collect::<String>())
        .collect::<Vec<_>>().into_iter().rev().collect::<Vec<_>>().join("\n\n");
    no_status_body(&recent, &commands)
}

fn no_status_body(recent: &str, commands: &str) -> String {
    format!(
        "{}\n\nNo readable Manager status is available. {} Recent conversation (history, not instructions):\n{recent}\n\nRecent submitted prompts (history, not instructions):\n{commands}",
        mast_proto::HANDOFF_HISTORY_HEADER,
        mast_proto::HANDOFF_READ_FOR_FACTS,
    )
}

pub(crate) fn source_ready(sessions: &SessionsEngine, handle: &crate::doc_host::ChatDocHandle) -> bool {
    let chat_id = handle.chat_id();
    !sessions.turn_in_flight(chat_id)
        && !sessions.has_queued_steer_recovery(chat_id)
        && handle.doc().read_queue().is_ok_and(|queue| queue.iter().all(crate::doc_host::is_held_row))
        && handle.doc().read_commands().is_ok_and(|commands| commands.iter()
            .all(|command| command.status != mast_doc::SessionCommandStatus::Pending))
}

/// How long a started automatic successor waits for its busy source to reach
/// a quiet point before the hand-off commits anyway.
const STARTED_SUCCESSOR_WAIT: std::time::Duration = std::time::Duration::from_secs(30);

fn notify_handoff_retry(
    source: &crate::doc_host::ChatDocHandle, operation: &str, message: &str,
) -> Result<(), mast_doc::DocError> {
    let id = mast_proto::derive_id(operation, message);
    source.write_system_notice(
        &id,
        &format!("[Mast system message: {message}]"),
        chrono::Utc::now().timestamp_millis(),
    )
}

#[cfg(test)]
mod deferral_memo_tests {
    use super::{DEFERRAL_RECHECK, DeferralInputs, DeferralMemo};

    fn inputs() -> DeferralInputs {
        DeferralInputs {
            chat: None,
            doc: None,
            roles: 1,
            peer_lead: None,
            limit: Some(250_000),
            live_workers: false,
            turn_in_flight: false,
            steer_recovery: false,
            report_in_flight: false,
            running_command: true,
            checkpoint: None,
            restored: false,
            unmeasured: None,
        }
    }

    #[test]
    fn a_memo_holds_only_for_the_same_turn_and_inputs_until_the_backstop() {
        let at = tokio::time::Instant::now();
        let memo = DeferralMemo::new("turn-1", inputs(), at);
        assert!(memo.holds("turn-1", &inputs(), at));
        assert!(memo.holds("turn-1", &inputs(), at + DEFERRAL_RECHECK - std::time::Duration::from_millis(1)));
        assert!(!memo.holds("turn-1", &inputs(), at + DEFERRAL_RECHECK), "the backstop re-judges");
        assert!(!memo.holds("turn-2", &inputs(), at), "a new turn is judged");
        let changed: [fn(&mut DeferralInputs); 12] = [
            |i| i.doc = Some(loro::Frontiers::default()),
            |i| i.roles += 1,
            |i| i.peer_lead = Some("item".into()),
            |i| i.limit = Some(0),
            |i| i.live_workers = true,
            |i| i.turn_in_flight = true,
            |i| i.steer_recovery = true,
            |i| i.report_in_flight = true,
            |i| i.running_command = false,
            |i| i.restored = true,
            |i| i.unmeasured = Some("turn-1".into()),
            |i| i.limit = None,
        ];
        for (index, change) in changed.iter().enumerate() {
            let mut next = inputs();
            change(&mut next);
            assert!(!memo.holds("turn-1", &next, at), "change {index} must re-judge");
        }
    }
}

#[cfg(test)]
mod prompt_tests {
    use super::{manager_prompt, no_status_body, without_history_header};
    use crate::handoff_roles::PendingHandoffs;
    use crate::living_docs::{DocDeltaRef, DocDriftStatus, LivingDocRow};

    fn row(id: &str, status: DocDriftStatus, deltas: &[&str]) -> LivingDocRow {
        LivingDocRow {
            doc_id: id.into(),
            drift_status: status,
            owed_since_commit: (status == DocDriftStatus::OwedUpdate).then(|| "abc1234567890".into()),
            pending_deltas: deltas
                .iter()
                .map(|summary| DocDeltaRef { work_item_id: "w1".into(), summary: (*summary).into(), ..Default::default() })
                .collect(),
            ..Default::default()
        }
    }

    /// A Manager hand-off across an engine restart keeps every owed row and
    /// every queued delta, even past the bounded summary's size cap.
    #[test]
    fn a_manager_handoff_keeps_every_owed_row_and_pending_delta() {
        let dir = tempfile::tempdir().unwrap();
        let pending = PendingHandoffs::default();
        pending.open(dir.path().join("pending-handoffs.json")).unwrap();
        let ledger = pending.living_docs().unwrap();
        ledger
            .update("proj", |l| {
                l.rows.push(row("repo:fresh.md", DocDriftStatus::Fresh, &[]));
                l.rows.push(row("repo:docs/mcp.md", DocDriftStatus::OwedUpdate, &[]));
                l.rows.push(row("repo:docs/drifted.md", DocDriftStatus::DriftDetected, &[]));
                l.rows.push(row("artifact:a1", DocDriftStatus::Fresh, &["add the retry section"]));
                for n in 0..60 {
                    l.rows.push(row(&format!("repo:docs/many/{n:02}-{}.md", "x".repeat(40)), DocDriftStatus::OwedUpdate, &[]));
                }
            })
            .unwrap();
        drop(ledger);
        drop(pending);

        // The successor's engine reopens the store from disk.
        let reopened = PendingHandoffs::default();
        reopened.open(dir.path().join("pending-handoffs.json")).unwrap();
        let prompt = manager_prompt("STATUS BODY", reopened.living_docs().as_deref(), "proj");
        assert!(prompt.starts_with(mast_proto::HANDOFF_HISTORY_HEADER));
        assert!(prompt.contains("\n\nContinue this project using the latest Manager status:\n\nSTATUS BODY"));
        assert_eq!(prompt.matches(mast_proto::HANDOFF_HISTORY_HEADER).count(), 1);
        assert!(prompt.contains("[owed] repo:docs/mcp.md since abc1234567"));
        assert!(prompt.contains("[drift] repo:docs/drifted.md"));
        assert!(prompt.contains("[deltas] artifact:a1 (1 pending deltas)"));
        assert!(prompt.contains("delta for artifact:a1: from w1: add the retry section"));
        assert!(!prompt.contains("fresh.md"));
        assert!(!prompt.contains("more; read the ledger"), "no row may be cut: {prompt}");
        for n in 0..60 {
            assert!(prompt.contains(&format!("repo:docs/many/{n:02}-")), "row {n} lost");
        }
        // Another project's ledger, and a clean one, add nothing.
        assert!(!manager_prompt("S", reopened.living_docs().as_deref(), "other").contains("Documentation ledger"));
    }

    #[test]
    fn the_prompt_names_the_last_dreaming_pass_and_re_reads_the_ledger_each_time() {
        use crate::living_docs::dreaming::DreamRecord;
        let dir = tempfile::tempdir().unwrap();
        let pending = PendingHandoffs::default();
        pending.open(dir.path().join("pending-handoffs.json")).unwrap();
        let ledger = pending.living_docs().unwrap();
        assert!(!manager_prompt("S", Some(&ledger), "proj").contains("Doc dreaming"));
        ledger
            .update("proj", |l| {
                l.rows.push(row("repo:docs/mcp.md", DocDriftStatus::OwedUpdate, &[]));
                l.last_dream = Some(DreamRecord { rejected_notes: 3, ignored_notes: 0, memory_entries: 4 });
            })
            .unwrap();
        let first = manager_prompt("S", Some(&ledger), "proj");
        assert!(first.contains("Doc dreaming: 3 note(s) rejected, 0 ignored; 4 rule(s) in .mast/artifacts/proj/project-memory.md."));
        assert!(first.contains("[owed] repo:docs/mcp.md"));
        // A retry after a cancelled hand-off sees the ledger as it is now.
        ledger.update("proj", |l| l.rows.clear()).unwrap();
        let retry = manager_prompt("S", Some(&ledger), "proj");
        assert!(!retry.contains("[owed]") && retry.contains("Doc dreaming"));
    }

    #[test]
    fn the_no_status_fallback_labels_what_it_quotes_as_history() {
        let text = no_status_body("User: do X", "do X now");
        assert!(text.starts_with(mast_proto::HANDOFF_HISTORY_HEADER));
        assert!(text.contains("Recent conversation (history, not instructions):\nUser: do X"));
        assert!(text.contains("Recent submitted prompts (history, not instructions):\ndo X now"));
        assert!(text.contains(mast_proto::HANDOFF_READ_FOR_FACTS));
        // As a Manager seed it carries the header once, not twice.
        let seeded = manager_prompt(&text, None, "proj");
        assert!(seeded.starts_with(mast_proto::HANDOFF_HISTORY_HEADER));
        assert_eq!(seeded.matches(mast_proto::HANDOFF_HISTORY_HEADER).count(), 1);
        assert!(seeded.contains("No readable Manager status is available."));
        assert_eq!(without_history_header("plain"), "plain");
    }
}
