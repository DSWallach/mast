//! The Required Actions list (Milestone 4): one entity used for the
//! Space-level views (embedded in Work Item Details and the Space-root
//! details) and the global surface (the Overview's right slot, opened by the
//! palette command / shortcut `OpenRequiredActions`).
//!
//! Each row shows the requested action, the work item path, the originating
//! Chat (or "Chat unavailable" when it was archived or deleted; the request
//! stays inspectable and resolvable), and the age. Optional detail is open by
//! default on decisions, selected requests, and lone open requests. The
//! auto-growing note box offers **Reply & resolve** (the primary action
//! while the origin Chat is available and the note is not
//! empty; Enter or Cmd+Enter): the note goes to the origin Chat as a normal
//! user message (`Re: "<request>": <note>`), and only once the host accepted
//! it does the request resolve with the same note. **Resolve** closes the
//! request without messaging (note optional). Cancel or Escape drops the
//! note. Open goes straight to the origin Chat when it can be opened; a
//! request answered by Reply & resolve offers Open chat on its resolved row.
//! Resolved history (the snapshot's recent window) is collapsed until opened.
//! Attention uses the theme's attention token (`chips::attention_color`).
//!
//! Reply delivery takes the composer's paths: an idle Chat gets its next Turn
//! through `ContinueChatForWorkItem` (message and command ids derived from
//! the reply's operation id, so a replay never sends twice; the host pins
//! the Chat's selected instruction revision and refuses a host that can't
//! deliver it), a busy one gets a `QueueMessage` row held for the turn end
//! (the composer's queue send). A queued Turn is re-read a few times so a
//! rejection (a context reset waiting on confirmation, an invalid execution
//! setup) keeps the request open instead of resolving it.
use std::collections::{HashMap, HashSet};
use std::sync::Arc;
use std::time::{Duration, Instant};

use gpui::{
    AnyElement, Context, Entity, EventEmitter, FocusHandle, Focusable, SharedString, Subscription,
    Window, div, prelude::*, px,
};
use mast_proto::work_outline::derive_id;
use mast_rpc::methods;
use mast_proto::{
    ContinueChatForWorkItemParams, ResolveUserActionRequestParams, WorkItemLaunchState,
    WorkItemPrompt, WorkOutlineError, WorkOutlineErrorCode,
};

use super::actions::OperationSlot;
use super::chips::{self, TextTooltip};
use super::model::OutlineChat;
use super::required_actions::{
    self, NeedsGroup, RequestScope, RequiredActionRow, RequiredActionRows, SpaceSnapshot,
};
use crate::composer::instruction_reset::send_failure_text;
use crate::composer::{ComposerInput, ComposerInputEvent, Wizard, WizardStep};
use crate::state::{AppState, Indicator};
use crate::theme::Theme;

#[path = "directive_card.rs"]
mod directive_card;
#[path = "origin_tail.rs"]
pub(crate) mod origin_tail;

/// Re-reads of a reply Turn the host still lists as queued before it counts
/// as accepted (a remote or offline host drains it later).
const REPLY_PROBES: usize = 6;
const REPLY_PROBE_DELAY: Duration = Duration::from_millis(500);

pub(crate) struct NativeInputRow {
    space_id: String,
    chat_id: String,
    title: String,
    item: Option<String>,
    input: mast_proto::AwaitingInput,
}

impl NativeInputRow {
    /// A tool or command approval, as opposed to a question.
    fn is_approval(&self) -> bool {
        self.input.questions.iter().any(mast_proto::UserInputQuestion::is_approval)
    }

    /// Whether the Needs you kind filter shows this input: approvals under
    /// Approvals, questions under Asks, both under All.
    fn shows_under(&self, filter: required_actions::NeedsFilter) -> bool {
        use required_actions::NeedsFilter;
        match filter {
            NeedsFilter::All => true,
            NeedsFilter::Asks => !self.is_approval(),
            NeedsFilter::Approvals => self.is_approval(),
            _ => false,
        }
    }
}

fn handoff_pr_references(
    status: &mast_engine::pr_ticket_cache::ChatLinkStatus,
) -> Vec<mast_proto::PullRequestRef> {
    status
        .pr_links
        .iter()
        .filter_map(|link| required_actions::parse_handoff_pr(&link.url))
        .collect()
}

/// The composer's notion of a busy Chat: its message queues.
fn chat_busy(state: &AppState, chat_id: &str) -> bool {
    matches!(
        state.indicator_for(chat_id, chrono::Utc::now()),
        Indicator::Working | Indicator::AwaitingInput
    )
}

fn proposed_approval_rule(row: &RequiredActionRow) -> Option<mast_proto::work_outline::ApprovalRule> {
    // The marker, not the title, says the engine's proposal tool made this card.
    if !row.rule_proposal || !row.text.starts_with(mast_proto::APPROVAL_RULE_PROPOSAL_TEXT_PREFIX) { return None; }
    let info = row.info.as_deref()?;
    if !info.starts_with("Review this proposed rule.") && !info.starts_with("Review this proposed rule and enter it in Space settings if approved.") { return None; }
    let json = info.split("\n\n").nth(1)?;
    let mut value: serde_json::Value = serde_json::from_str(json).ok()?;
    let object = value.as_object_mut()?;
    if object.keys().any(|key| !matches!(key.as_str(), "label" | "harness" | "argvPrefix" | "commandRegex" | "cwdScope" | "repositoryExecutable" | "sha256")) { return None; }
    let digest = match object.remove("sha256") {
        Some(value) => Some(value.as_str()?.to_owned()),
        None => None,
    };
    let executable = match object.remove("repositoryExecutable") {
        Some(value) => Some(value.as_str()?.to_owned()),
        None => None,
    };
    object.insert("id".into(), serde_json::json!(derive_id(&row.request_id, "approval-rule")));
    object.insert("createdBy".into(), serde_json::json!(format!("agent:{}", row.chat_id)));
    object.insert("enabled".into(), serde_json::json!(true));
    let mut rule: mast_proto::work_outline::ApprovalRule = serde_json::from_value(value).ok()?;
    rule.constraints = Some(mast_proto::work_outline::ApprovalRuleConstraints {
        environment: Some(Vec::new()),
        repository_executable: executable.map(|path| mast_proto::work_outline::RepositoryApprovalExecutable { path, sha256: digest }),
    });
    // A script rule is accepted only with the digest the user was shown.
    let pinned = rule.constraints.as_ref().and_then(|constraints| constraints.repository_executable.as_ref());
    if pinned.is_some_and(|script| !script.sha256.as_deref().is_some_and(|digest| digest.len() == 64 && digest.bytes().all(|byte| matches!(byte, b'0'..=b'9' | b'a'..=b'f')))) { return None; }
    if rule.label.trim().is_empty() || (rule.argv_prefix.is_empty() && rule.command_regex.as_deref().is_none_or(str::is_empty))
        || rule.cwd_scope.as_deref().is_some_and(|cwd| !std::path::Path::new(cwd).is_absolute()) || rule.validate().is_err() { return None; }
    Some(rule)
}

/// Whether the busy-Chat queue send can reach `chat_id`'s host (the
/// composer's check; without an engine the call itself reports it).
fn queue_supported(state: &AppState, chat_id: &str) -> bool {
    let capability = mast_proto::capabilities::MESSAGE_QUEUE_V1;
    state.engine().is_none_or(|engine| {
        engine.engine_info().supports(capability) && state.chat_host_supports(chat_id, capability)
    })
}

/// Whether `chat_id`'s host replays a `QueueMessage` id it already holds, has
/// delivered or sent (and refuses a rejected one). Without it, re-sending the
/// delivery's id to confirm an earlier send could queue the text a second
/// time, so the confirmation is refused instead.
fn queue_replay_supported(state: &AppState, chat_id: &str) -> bool {
    let capability = mast_proto::capabilities::MESSAGE_QUEUE_ID_REPLAY_V1;
    state.engine().is_none_or(|engine| {
        engine.engine_info().supports(capability) && state.chat_host_supports(chat_id, capability)
    })
}

fn live_native_input<'a>(
    state: &'a AppState,
    chat_id: &str,
    now: chrono::DateTime<chrono::Utc>,
) -> Option<&'a mast_proto::AwaitingInput> {
    let chat = state.chats.iter().find(|chat| chat.id == chat_id)?;
    mast_proto::view::live_awaiting_input(chat, &state.sessions, now)
}

pub(crate) fn pending_native_inputs(
    state: &AppState,
    spaces: &[SpaceSnapshot],
    chats: &[OutlineChat],
    scope: &RequestScope,
) -> Vec<NativeInputRow> {
    let now = chrono::Utc::now();
    let mut pending = Vec::new();
    let mut seen = HashSet::new();
    for session in &state.sessions {
        if mast_proto::view::effective_indicator(Some(session), now) != Indicator::AwaitingInput {
            continue;
        }
        if !seen.insert(session.chat_id.as_str()) {
            continue;
        }
        let Some(input) = live_native_input(state, &session.chat_id, now)
            .filter(|input| !input.questions.is_empty())
        else {
            continue;
        };
        let Some(chat) = chats.iter().find(|chat| chat.id == session.chat_id) else {
            continue;
        };
        let Some(space_id) = &chat.space_id else {
            continue;
        };
        let snapshot = spaces
            .iter()
            .find(|space| &space.space_id == space_id)
            .map(|space| &space.snapshot);
        let item = snapshot
            .and_then(|snapshot| crate::chat_work_context::assigned_item(snapshot, &chat.id));
        let in_scope = match scope {
            RequestScope::Global => true,
            RequestScope::Space(space) => space == space_id,
            RequestScope::Subtree {
                space_id: space,
                item_id,
            } => {
                space == space_id
                    && item.zip(snapshot).is_some_and(|(item, snapshot)| {
                        item == item_id.as_str()
                            || super::model::descendants(snapshot, item_id).contains(item)
                    })
            }
        };
        if !in_scope {
            continue;
        }
        pending.push(NativeInputRow {
            space_id: space_id.clone(),
            chat_id: chat.id.clone(),
            title: chat.title.clone(),
            item: item
                .zip(snapshot)
                .and_then(|(item, snapshot)| snapshot.item(item))
                .map(|item| item.title.clone()),
            input: input.clone(),
        });
    }
    pending
}

fn native_answer_supported(state: &AppState, chat_id: &str) -> bool {
    let capability = mast_proto::capabilities::RESPOND_SCOPED_LIVE_INPUT_V1;
    state.engine().is_none_or(|engine| {
        engine.engine_info().supports(capability) && state.chat_host_supports(chat_id, capability)
    })
}

/// A delivery that did not complete. `rejected`: the host refused this send
/// itself (nothing went out under its id), so another try must use a new
/// attempt id; any other failure is retried under the same id.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct DeliveryError {
    pub message: String,
    pub rejected: bool,
}

impl DeliveryError {
    fn failed(message: String) -> Self {
        Self { message, rejected: false }
    }
}

/// Deliver `message` to `chat_id` as a user message, with the composer's
/// paths: an idle Chat gets its next Turn through `ContinueChatForWorkItem`
/// (idempotent per `operation_id`), a busy one a held `QueueMessage` row.
/// Shared by Reply & resolve and by answering a plan question. The error is
/// user-readable.
pub(crate) fn deliver_user_message<T: 'static>(
    state: Entity<AppState>,
    chat_id: String,
    message: String,
    operation_id: String,
    cx: &mut Context<T>,
) -> gpui::Task<Result<(), String>> {
    let task = deliver_user_message_checked(state, chat_id, message, operation_id, cx);
    cx.background_spawn(async move { task.await.map_err(|error| error.message) })
}

/// [`deliver_user_message`] that also reports whether the host rejected the
/// send, for callers that retry under a new attempt id.
pub(crate) fn deliver_user_message_checked<T: 'static>(
    state: Entity<AppState>,
    chat_id: String,
    message: String,
    operation_id: String,
    cx: &mut Context<T>,
) -> gpui::Task<Result<(), DeliveryError>> {
    let (busy, supported, replay_supported, actions) = {
        let state = state.read(cx);
        (
            chat_busy(state, &chat_id),
            queue_supported(state, &chat_id),
            queue_replay_supported(state, &chat_id),
            state.work_outline_actions(),
        )
    };
    if busy && !supported {
        return gpui::Task::ready(Err(DeliveryError::failed(
            "Update the chat\u{2019}s engine to queue messages during a response.".into(),
        )));
    }
    let queue_error = |error: WorkOutlineError| DeliveryError {
        rejected: error.message.contains(mast_proto::REJECTED_MESSAGE_ID_ERROR),
        message: if error.message.contains(mast_proto::REJECTED_MESSAGE_ID_ERROR) {
            rejected_reply_text(Some("the Chat refused the earlier send"))
        } else {
            send_failure_text(&error.message)
        },
    };
    let executor = cx.background_executor().clone();
    cx.background_spawn(async move {
        if busy {
            // The id the idle path derives for this operation, so a retry that
            // finds the Chat in the other state still replays one delivery.
            // Not gated on `replay_supported`: a first send must work on older
            // hosts, so a lost-reply retry there may queue the text twice.
            let message_id = derive_id(&operation_id, mast_proto::work_outline::roles::MESSAGE);
            return actions
                .queue_message(&chat_id, &message, Some(&message_id))
                .await
                .map(drop)
                .map_err(queue_error);
        }
        let params = ContinueChatForWorkItemParams {
            chat_id,
            prompt: WorkItemPrompt {
                text: message,
                attachments: Vec::new(),
            },
            operation_id,
            // The user's own reply: never held by a quota cap, the same as
            // the busy-Chat path through `queue_message`.
            origin: mast_proto::TurnOrigin::User,
        };
        // The id an earlier busy-Chat send of this operation held its row under.
        let held_id = derive_id(&params.operation_id, mast_proto::work_outline::roles::MESSAGE);
        let mut reply = actions.continue_chat_for_work_item(params.clone()).await;
        // The same operation id replays without writing: re-read a queued
        // Turn so a prompt rejection keeps the request open.
        for _ in 0..REPLY_PROBES {
            if !matches!(&reply, Ok(r) if r.state == WorkItemLaunchState::Queued) {
                break;
            }
            executor.timer(REPLY_PROBE_DELAY).await;
            reply = actions.continue_chat_for_work_item(params.clone()).await;
        }
        // The idle path cannot verify a row an earlier busy-Chat send held
        // and that has since drained into the transcript (it reports the id
        // as taken). `QueueMessage` replays an id the Chat already holds, so
        // it answers whether that delivery happened. A host that does not
        // replay ids could queue the text again instead, so it is not asked.
        if matches!(&reply, Err(e) if e.code == WorkOutlineErrorCode::OperationConflict) {
            if !replay_supported {
                return Err(DeliveryError::failed(
                    "Can\u{2019}t confirm the earlier reply reached the chat: update the chat\u{2019}s engine, or check the chat before answering again. The request stays open."
                        .into(),
                ));
            }
            return actions
                .queue_message(&params.chat_id, &params.prompt.text, Some(&held_id))
                .await
                .map(drop)
                .map_err(queue_error);
        }
        match reply {
            Ok(reply) if reply.state == WorkItemLaunchState::Rejected => Err(DeliveryError {
                message: rejected_reply_text(reply.detail.as_deref()),
                rejected: true,
            }),
            Ok(_) => Ok(()),
            Err(error) => Err(DeliveryError::failed(reply_error_text(&error))),
        }
    })
}

/// One Reply & resolve intent. The reply goes out at most once: the message
/// id derives from `operation_id`, and once the host accepted the send a
/// retry only resolves.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct ReplyIntent {
    pub operation_id: String,
    pub chat_id: String,
    pub note: String,
    pub message: String,
    pub outcome: String,
    /// The decision word the message carries ("chosen" for an option, whose
    /// resolve outcome is "done"), which the delivery id derives from.
    pub message_outcome: String,
    pub option_id: Option<String>,
    /// The host accepted the send (queued or written).
    pub sent: bool,
}

/// A Reply & resolve that finished: the resolved row offers Open chat.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct RepliedRequest {
    pub request_id: String,
    pub chat_id: String,
    pub chat_label: String,
}

/// A reply Turn the host rejected (a context reset waiting on confirmation,
/// an execution setup that no longer validates, ...). The request stays open.
fn rejected_reply_text(detail: Option<&str>) -> String {
    let detail = detail
        .map(str::trim)
        .filter(|detail| !detail.is_empty())
        .unwrap_or("the Chat refused it");
    format!(
        "Reply not delivered: {}. The request stays open.",
        detail.trim_end_matches('.')
    )
}

/// A refused reply send, worded like the composer's failed send.
fn reply_error_text(error: &WorkOutlineError) -> String {
    if super::actions::is_unsupported(error) {
        "Replying isn\u{2019}t available on this host yet. Resolve still records your note.".into()
    } else if error.code == WorkOutlineErrorCode::Capability {
        // The host's own actionable instruction-delivery message.
        error.message.clone()
    } else {
        send_failure_text(&error.message)
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum RequiredActionsEvent {
    /// Open the origin Chat (only emitted when it is available).
    OpenChat(String),
    /// Open the request's work item in details.
    OpenItem { space_id: String, item_id: String },
    /// Review proposals in the owning item's or Space's details.
    OpenProposals { space_id: String, item_id: String },
    /// "Open diff" on a project's directive card: the hand-off contents.
    OpenDirectiveDiff { space_id: String, item_id: String },
    /// The compact directive line of an item page: reveal its Directives section.
    OpenDirectives { space_id: String, item_id: String },
    /// The global surface's close button.
    Close,
}

pub(crate) struct RequiredActionsList {
    state: Entity<AppState>,
    pub(crate) scope: RequestScope,
    /// The global surface draws its own frame (title, count, close).
    global: bool,
    spaces: Vec<SpaceSnapshot>,
    chats: Arc<Vec<OutlineChat>>,
    note_input: Entity<ComposerInput>,
    approval_label_input: Entity<ComposerInput>,
    approval_prefix_input: Entity<ComposerInput>,
    approval_draft: Option<(String, String, String, mast_proto::work_outline::ApprovalRule)>,
    native_answer: Option<(String, Wizard)>,
    native_answer_input: Entity<ComposerInput>,
    reply_inputs: HashMap<String, Entity<ComposerInput>>,
    choice_focus: HashMap<String, FocusHandle>,
    /// Complete PR links for chats relevant to a branch-only handoff.
    handoff_chat_links: HashMap<String, (Instant, Vec<mast_proto::PullRequestRef>)>,
    handoff_chat_links_pending: HashSet<String>,
    /// The request whose resolve note is open (one at a time).
    pub(crate) resolving: Option<String>,
    /// The directive cards drawn here, by project item id.
    directive_cards: HashMap<String, directive_card::CardState>,
    /// Cards open on first draw (the previews); folded otherwise.
    #[cfg(feature = "snapshot")]
    pub(crate) directive_cards_open: bool,
    decision: Option<String>,
    /// Explicit detail visibility choices for open requests.
    info_visibility: HashMap<String, bool>,
    /// Each capped card's body scroll (R13 card height cap), by card selector.
    card_scroll: HashMap<String, gpui::ScrollHandle>,
    /// The list being drawn has exactly one open row.
    single_open: bool,
    selected_request: Option<String>,
    /// The kind filter over the global list (R13).
    needs_filter: required_actions::NeedsFilter,
    /// The width the list is shown at; the origin column needs room.
    panel_width: f32,
    scroll: gpui::ScrollHandle,
    pub(crate) history_open: bool,
    /// One operation id per request, reused across retries of the same note.
    ops: HashMap<String, OperationSlot>,
    in_flight: HashSet<String>,
    /// Reply & resolve intents by request id (kept until the resolve lands).
    pub(crate) replies: HashMap<String, ReplyIntent>,
    /// Attempt number per request: bumped when the host rejects a delivery,
    /// which gives the next try a new delivery id (the host replays a
    /// rejected id as rejected). Kept in memory; a restart starts at zero and
    /// meets the rejection once more before bumping.
    reply_attempts: HashMap<String, u32>,
    /// Requests answered by Reply & resolve here, newest last.
    pub(crate) replied: Vec<RepliedRequest>,
    /// Show "Replied to <Chat> · Open chat" for the latest reply (until the
    /// next note opens).
    reply_notice: bool,
    pub(crate) error: Option<String>,
    /// The Chat the error is about (its Open chat link), e.g. a reply the
    /// host held for a context-reset confirmation.
    error_chat: Option<String>,
    focus: FocusHandle,
    /// The origin column's held chat watch and per-request turns.
    pub(crate) origin_tail: origin_tail::OriginTail,
    /// Opens a system request's PR per the web-link preference (set by the
    /// host; the browser without it).
    pub(crate) shell: Option<gpui::WeakEntity<crate::shell::Shell>>,
    _subscriptions: Vec<Subscription>,
}

impl EventEmitter<RequiredActionsEvent> for RequiredActionsList {}

/// The card's detail with the warning a rule proposal needs in front: a lookalike cannot be
/// accepted at all, and a card for a Space hosted elsewhere is accepted on the host.
fn proposal_source(source: impl std::fmt::Display, unverified_proposal: bool, host_notice: Option<&str>) -> String {
    if unverified_proposal {
        format!("**This card was not made by Mast\u{2019}s rule proposal tool, so it cannot be accepted.** Ask the agent to propose the rule again, or decline this card.\n\n{source}")
    } else if let Some(host) = host_notice {
        format!("**Accept this rule on {host}.** Only the Space\u{2019}s host device can check who proposed it.\n\n{source}")
    } else {
        source.to_string()
    }
}

impl RequiredActionsList {
    /// Fold every request's detail and every directive card back to collapsed,
    /// for when the section that holds them closes without a toggle.
    pub(super) fn collapse_nested(&mut self, cx: &mut Context<Self>) {
        self.info_visibility.clear();
        for card in self.directive_cards.values_mut() {
            card.collapse();
        }
        cx.notify();
    }

    fn accept_approval_proposal(&mut self, row: RequiredActionRow, rule: mast_proto::work_outline::ApprovalRule, cx: &mut Context<Self>) {
        let request_id = row.request_id.clone();
        if !self.in_flight.insert(request_id.clone()) { return; }
        self.clear_error();
        let operation_id = derive_id(&request_id, "approval-rule-save");
        let task = self.state.read(cx).work_outline_actions().mutate(mast_proto::WorkOutlineMutation::SetApprovalRule(mast_proto::SetApprovalRuleParams {
            space_id: row.space_id, rule, operation_id,
        edit_environment: false, }));
        cx.spawn(async move |this, cx| {
            let result = task.await;
            this.update(cx, |this, cx| match result {
                Ok(_) => this.send_resolve(request_id.clone(), Some("Approval rule enabled".into()), derive_id(&request_id, "approval-rule-resolve"), None, Some("approved".into()), None, cx),
                Err(error) => { this.in_flight.remove(&request_id); this.error = Some(error.message); cx.notify(); }
            }).ok();
        }).detach();
    }
    pub(crate) fn new(
        state: Entity<AppState>,
        scope: RequestScope,
        global: bool,
        cx: &mut Context<Self>,
    ) -> Self {
        // The generic composer context, like the other editors: Enter (or
        // Cmd+Enter) submits, Shift+Enter breaks a line; the box grows.
        let note_input = cx.new(|cx| {
            ComposerInput::new("Optional note", cx)
                .with_text_metrics(12.0, 18.0)
                .with_auto_grow()
        });
        let approval_label_input = cx.new(|cx| ComposerInput::new("Rule label", cx).with_single_line().with_text_metrics(12.0, 18.0));
        let approval_prefix_input = cx.new(|cx| ComposerInput::new("Command prefix", cx).with_single_line().with_text_metrics(12.0, 18.0));
        let native_answer_input = cx.new(|cx| ComposerInput::new("Your answer", cx).with_auto_grow().with_text_metrics(12.0, 18.0));
        let subscriptions = vec![
            cx.subscribe(&note_input, |this: &mut Self, _, event, cx| match event {
                ComposerInputEvent::Submitted | ComposerInputEvent::ModifiedSubmitted => {
                    this.submit_note(cx)
                }
                // Reply & resolve enables as soon as a note is typed.
                ComposerInputEvent::Edited => cx.notify(),
                _ => {}
            }),
            cx.observe(&state, |_: &mut Self, _, cx| cx.notify()),
            cx.subscribe(&native_answer_input, |this: &mut Self, _, event, cx| match event {
                ComposerInputEvent::Submitted | ComposerInputEvent::ModifiedSubmitted => this.advance_native_answer(cx),
                ComposerInputEvent::Edited => cx.notify(),
                _ => {}
            }),
            // Drop the origin column's chat watch with the list.
            cx.on_release(|this: &mut Self, cx| {
                let state = this.state.clone();
                this.origin_tail.release(&state, cx);
            }),
        ];
        Self {
            state,
            scope,
            global,
            spaces: Vec::new(),
            chats: Arc::default(),
            note_input,
            approval_label_input,
            approval_prefix_input,
            approval_draft: None,
            native_answer: None,
            native_answer_input,
            reply_inputs: HashMap::new(),
            choice_focus: HashMap::new(),
            handoff_chat_links: HashMap::new(),
            handoff_chat_links_pending: HashSet::new(),
            resolving: None,
            directive_cards: HashMap::new(),
            #[cfg(feature = "snapshot")]
            directive_cards_open: false,
            decision: None,
            info_visibility: HashMap::new(),
            card_scroll: HashMap::new(),
            single_open: false,
            selected_request: None,
            needs_filter: required_actions::NeedsFilter::All,
            panel_width: 0.0,
            scroll: gpui::ScrollHandle::new(),
            history_open: false,
            ops: HashMap::new(),
            in_flight: HashSet::new(),
            replies: HashMap::new(),
            reply_attempts: HashMap::new(),
            replied: Vec::new(),
            reply_notice: false,
            error: None,
            error_chat: None,
            focus: cx.focus_handle(),
            origin_tail: origin_tail::OriginTail::default(),
            shell: None,
            _subscriptions: subscriptions,
        }
    }

    /// Fed by the host every frame it renders the list.
    /// The width the surface shows the list at (the origin column needs 760 px).
    pub(crate) fn set_panel_width(&mut self, width: f32) {
        self.panel_width = width;
    }

    pub(crate) fn set_data(&mut self, spaces: Vec<SpaceSnapshot>, chats: Arc<Vec<OutlineChat>>) {
        self.spaces = spaces;
        self.chats = chats;
    }

    /// Drop the origin column's chat watch now. Closing the panel calls this
    /// so the watch doesn't wait for the last handle to the list to go.
    pub(crate) fn release_origin_tail(&mut self, cx: &mut Context<Self>) {
        let state = self.state.clone();
        self.origin_tail.release(&state, cx);
    }

    pub(crate) fn focus_handle(&self) -> &FocusHandle {
        &self.focus
    }

    pub(crate) fn select_request(&mut self, request_id: String, cx: &mut Context<Self>) {
        self.selected_request = Some(request_id);
        self.scroll.set_offset(gpui::Point::default());
        cx.notify();
    }

    pub(crate) fn external_decision(&mut self, request_id: String, decision: crate::menu_bar::RequestDecision, cx: &mut Context<Self>) {
        use crate::menu_bar::RequestDecision;
        use mast_proto::work_outline_user_actions::UserActionKind;
        let Some(row) = self.open_row(&request_id) else { return; };
        if !row.chat_available || row.system || self.in_flight.contains(&request_id) || self.replied_to(&request_id).is_some() { return; }
        let valid = match &decision {
            RequestDecision::Approve | RequestDecision::Decline => row.kind == UserActionKind::Approve,
            RequestDecision::Choose(id) => row.kind == UserActionKind::Choose && row.options.iter().any(|option| &option.id == id),
        };
        if !valid { return; }
        match decision {
            RequestDecision::Approve => self.decide(request_id, "approved".into(), String::new(), cx),
            RequestDecision::Decline => self.decide(request_id, "declined".into(), String::new(), cx),
            RequestDecision::Choose(id) => self.choose_option(request_id, id, cx),
        }
    }

    pub(crate) fn external_dismiss(&mut self, request_id: String, _via: &'static str, cx: &mut Context<Self>) {
        if self.open_row(&request_id).is_none() || self.in_flight.contains(&request_id) || self.replied_to(&request_id).is_some() {
            return;
        }
        self.decide(request_id, "dismissed".into(), String::new(), cx);
    }

    pub(crate) fn rows(&self) -> RequiredActionRows {
        required_actions::collect_rows(&self.spaces, &self.chats, &self.scope)
    }

    fn ensure_handoff_chat_links(&mut self, chat_id: String, cx: &mut Context<Self>) {
        if self
            .handoff_chat_links
            .get(&chat_id)
            .is_some_and(|(at, _)| at.elapsed() < Duration::from_secs(120))
            || self.handoff_chat_links_pending.contains(&chat_id)
        {
            return;
        }
        let Some(engine) = self.state.read(cx).engine().cloned() else {
            return;
        };
        self.handoff_chat_links_pending.insert(chat_id.clone());
        cx.spawn(async move |this, cx| {
            let response = engine
                .client()
                .call(
                    mast_rpc::methods::CHAT_LINK_STATUS,
                    serde_json::json!({"chatId": chat_id}),
                )
                .await;
            this.update(cx, |this, cx| {
                this.handoff_chat_links_pending.remove(&chat_id);
                let references = response
                    .ok()
                    .and_then(|value| {
                        serde_json::from_value::<mast_engine::pr_ticket_cache::ChatLinkStatus>(
                            value,
                        )
                        .ok()
                    })
                    .map(|status| handoff_pr_references(&status))
                    .or_else(|| {
                        this.handoff_chat_links
                            .get(&chat_id)
                            .map(|(_, references)| references.clone())
                    })
                    .unwrap_or_default();
                this.handoff_chat_links
                    .insert(chat_id, (Instant::now(), references));
                cx.notify();
            })
            .ok();
        })
        .detach();
    }

    #[cfg(test)]
    pub(crate) fn set_handoff_chat_links_for_test(
        &mut self,
        chat_id: &str,
        status: &mast_engine::pr_ticket_cache::ChatLinkStatus,
        cx: &mut Context<Self>,
    ) {
        self.handoff_chat_links.insert(
            chat_id.to_owned(),
            (Instant::now(), handoff_pr_references(status)),
        );
        cx.notify();
    }

    /// Open the note field for `request_id`.
    pub(crate) fn begin_resolve(
        &mut self,
        request_id: String,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        // A reply that was sent but not yet resolved keeps its note.
        let note = self
            .replies
            .get(&request_id)
            .map(|intent| intent.note.clone())
            .unwrap_or_default();
        let can_reply = self
            .open_row(&request_id)
            .is_some_and(|row| row.chat_available);
        let placeholder = if can_reply {
            "Reply to the agent, or a note"
        } else {
            "Optional note"
        };
        self.resolving = Some(request_id);
        self.decision = None;
        self.reply_notice = false;
        self.clear_error();
        self.note_input.update(cx, |input, cx| {
            input.set_placeholder(placeholder, cx);
            input.set_text(note, cx);
        });
        let handle = self.note_input.read(cx).focus_handle(cx);
        window.focus(&handle, cx);
        cx.notify();
    }

    pub(crate) fn cancel_resolve(&mut self, cx: &mut Context<Self>) {
        self.resolving = None;
        self.decision = None;
        cx.notify();
    }

    #[cfg(test)]
    pub(crate) fn choice_focus(&self, id: &str) -> Option<FocusHandle> {
        self.choice_focus.get(id).cloned()
    }

    #[cfg(test)]
    pub(crate) fn inline_reply_input(&self, id: &str) -> Option<Entity<ComposerInput>> {
        self.reply_inputs.get(id).cloned()
    }

    #[cfg(test)]
    pub(crate) fn note_input(&self) -> Entity<ComposerInput> {
        self.note_input.clone()
    }

    /// Tests drive the note through this.
    #[cfg(test)]
    pub(crate) fn set_note(&mut self, text: &str, cx: &mut Context<Self>) {
        self.note_input
            .update(cx, |input, cx| input.set_text(text, cx));
    }

    fn open_row(&self, request_id: &str) -> Option<RequiredActionRow> {
        self.rows()
            .open
            .into_iter()
            .find(|row| row.request_id == request_id)
    }

    fn clear_error(&mut self) {
        self.error = None;
        self.error_chat = None;
    }

    /// The typed note, trimmed and capped like a resolution note.
    fn typed_note(&self, cx: &gpui::App) -> String {
        self.note_input
            .read(cx)
            .text()
            .trim()
            .chars()
            .take(mast_proto::user_action_limits::MAX_NOTE_CHARS)
            .collect()
    }

    /// Enter / Cmd+Enter in the note box: Reply & resolve when it is
    /// available (origin Chat open, note typed), else Resolve.
    pub(crate) fn submit_note(&mut self, cx: &mut Context<Self>) {
        let Some(request_id) = self.resolving.clone() else {
            return;
        };
        if let Some(outcome) = self.decision.clone() {
            let note = self.typed_note(cx);
            self.decide(request_id, outcome, note, cx);
            return;
        }
        let can_reply = self.open_row(&request_id).is_some_and(|row| {
            required_actions::reply_unavailable_reason(&row, &self.typed_note(cx)).is_none()
        });
        if can_reply {
            self.submit_reply(cx);
        } else {
            self.submit_resolve(cx);
        }
    }

    /// Resolve the request whose note is open, with the typed note.
    pub(crate) fn submit_resolve(&mut self, cx: &mut Context<Self>) {
        let Some(request_id) = self.resolving.clone() else {
            return;
        };
        let note = self.typed_note(cx);
        self.decide(request_id, "dismissed".into(), note, cx);
    }

    /// Reply & resolve the request whose note is open.
    pub(crate) fn submit_reply(&mut self, cx: &mut Context<Self>) {
        let Some(request_id) = self.resolving.clone() else {
            return;
        };
        let note = self.typed_note(cx);
        self.reply_and_resolve(request_id, note, cx);
    }

    /// `resolveUserActionRequest` (idempotent per request + note).
    pub(crate) fn resolve(
        &mut self,
        request_id: String,
        note: Option<String>,
        cx: &mut Context<Self>,
    ) {
        if !self.in_flight.insert(request_id.clone()) {
            return;
        }
        self.clear_error();
        let operation_id = self
            .ops
            .entry(request_id.clone())
            .or_default()
            .id_for(note.as_deref().unwrap_or(""));
        self.send_resolve(
            request_id,
            note,
            operation_id,
            None,
            Some("dismissed".into()),
            None,
            cx,
        );
    }

    fn complete_merged_item(&mut self, row: RequiredActionRow, cx: &mut Context<Self>) {
        let request_id = row.request_id.clone();
        if !self.in_flight.insert(request_id.clone()) { return; }
        let task = self.state.read(cx).work_outline_actions().mutate(
            mast_proto::WorkOutlineMutation::UpdateWorkItem(mast_proto::UpdateWorkItemParams {
                work_item_id: row.work_item_id,
                changes: mast_proto::WorkItemChanges {
                    status: Some(mast_proto::WorkItemStatus::Completed),
                    completion_request_id: Some(request_id.clone()),
                    ..Default::default()
                },
                operation_id: super::actions::new_operation_id(),
            })
        );
        self.clear_error();
        cx.spawn(async move |this, cx| {
            let result = task.await;
            this.update(cx, |this, cx| {
                this.in_flight.remove(&request_id);
                if let Err(error) = result { this.error = Some(error.message); }
                cx.notify();
            }).ok();
        }).detach();
    }

    /// Reply & resolve: send `note` to the request's origin Chat as a user
    /// message, then resolve with the same note once the host accepted it.
    /// One operation id per intent (same note): a retry never sends twice,
    /// and after "sent but not resolved" it only resolves.
    pub(crate) fn reply_and_resolve(
        &mut self,
        request_id: String,
        note: String,
        cx: &mut Context<Self>,
    ) {
        if self.in_flight.contains(&request_id) || self.replied_to(&request_id).is_some() {
            return;
        }
        let pending = self.replies.get(&request_id).cloned();
        let intent = match pending {
            // Sent already: the message went out with that note.
            Some(intent) if intent.sent => intent,
            Some(intent) if intent.note == note => intent,
            _ => {
                let Some(row) = self.open_row(&request_id) else {
                    return;
                };
                if required_actions::reply_unavailable_reason(&row, &note).is_some() {
                    return;
                }
                let outcome =
                    if row.kind == mast_proto::work_outline_user_actions::UserActionKind::Choose {
                        "chosen"
                    } else {
                        "answered"
                    };
                let message =
                    required_actions::decision_message(&row.text, &request_id, outcome, &note);
                ReplyIntent {
                    operation_id: required_actions::reply_operation_id(
                        &request_id,
                        outcome,
                        &note,
                        self.reply_attempt(&request_id),
                    ),
                    chat_id: row.chat_id.clone(),
                    message,
                    outcome: outcome.into(),
                    message_outcome: outcome.into(),
                    option_id: None,
                    note,
                    sent: false,
                }
            }
        };
        self.replies.insert(request_id.clone(), intent.clone());
        self.in_flight.insert(request_id.clone());
        self.clear_error();
        cx.notify();
        if intent.sent {
            self.resolve_reply(request_id, intent, cx);
        } else {
            self.send_reply(request_id, intent, cx);
        }
    }

    pub(crate) fn choose_option(
        &mut self,
        request_id: String,
        option_id: String,
        cx: &mut Context<Self>,
    ) {
        if self.in_flight.contains(&request_id) || self.replied_to(&request_id).is_some() {
            return;
        }
        if let Some(intent) = self
            .replies
            .get(&request_id)
            .filter(|intent| intent.sent)
            .cloned()
        {
            self.in_flight.insert(request_id.clone());
            self.clear_error();
            self.resolve_reply(request_id, intent, cx);
            return;
        }
        let Some(row) = self.open_row(&request_id) else {
            return;
        };
        if !row.chat_available || row.system {
            return;
        }
        let Some(option) = row.options.iter().find(|option| option.id == option_id) else {
            return;
        };
        let note = option.label.clone();
        let attempt = self.reply_attempt(&request_id);
        let intent = self
            .replies
            .get(&request_id)
            .filter(|intent| intent.option_id.as_deref() == Some(option_id.as_str()))
            .cloned()
            .unwrap_or_else(|| {
                let message =
                    required_actions::decision_message(&row.text, &request_id, "chosen", &note);
                ReplyIntent {
                    operation_id: required_actions::reply_operation_id(
                        &request_id,
                        "chosen",
                        &note,
                        attempt,
                    ),
                    chat_id: row.chat_id.clone(),
                    message,
                    note,
                    outcome: "done".into(),
                    message_outcome: "chosen".into(),
                    option_id: Some(option_id),
                    sent: false,
                }
            });
        self.replies.insert(request_id.clone(), intent.clone());
        self.in_flight.insert(request_id.clone());
        self.clear_error();
        cx.notify();
        self.send_reply(request_id, intent, cx);
    }

    fn decide(
        &mut self,
        request_id: String,
        outcome: String,
        note: String,
        cx: &mut Context<Self>,
    ) {
        if self.in_flight.contains(&request_id) {
            return;
        }
        let Some(row) = self.open_row(&request_id) else {
            return;
        };
        if row.system || !row.chat_available {
            if !row.system && outcome != "dismissed" {
                self.error = Some("The requesting chat is unavailable".into());
                cx.notify();
                return;
            }
            self.in_flight.insert(request_id.clone());
            self.clear_error();
            let operation_id = super::actions::new_operation_id();
            self.send_resolve(
                request_id,
                (!note.is_empty()).then_some(note),
                operation_id,
                None,
                Some(outcome),
                None,
                cx,
            );
            return;
        }
        let attempt = self.reply_attempt(&request_id);
        let intent = self
            .replies
            .get(&request_id)
            .filter(|intent| intent.sent)
            .cloned()
            .unwrap_or_else(|| {
                let message =
                    required_actions::decision_message(&row.text, &request_id, &outcome, &note);
                ReplyIntent {
                    operation_id: required_actions::reply_operation_id(
                        &request_id,
                        &outcome,
                        &note,
                        attempt,
                    ),
                    chat_id: row.chat_id.clone(),
                    message,
                    note,
                    message_outcome: outcome.clone(),
                    outcome,
                    option_id: None,
                    sent: false,
                }
            });
        self.replies.insert(request_id.clone(), intent.clone());
        self.in_flight.insert(request_id.clone());
        self.clear_error();
        cx.notify();
        if intent.sent {
            self.resolve_reply(request_id, intent, cx);
        } else {
            self.send_reply(request_id, intent, cx);
        }
    }

    fn send_reply(&mut self, request_id: String, intent: ReplyIntent, cx: &mut Context<Self>) {
        let delivery = deliver_user_message_checked(
            self.state.clone(),
            intent.chat_id.clone(),
            intent.message.clone(),
            intent.operation_id.clone(),
            cx,
        );
        let chat_id = intent.chat_id.clone();
        cx.spawn(async move |this, cx| {
            let outcome = delivery.await;
            this.update(cx, |this, cx| match outcome {
                Ok(()) => {
                    let mut intent = intent;
                    intent.sent = true;
                    this.replies.insert(request_id.clone(), intent.clone());
                    this.resolve_reply(request_id, intent, cx);
                }
                Err(error) => {
                    if error.rejected {
                        this.next_reply_attempt(&request_id);
                    }
                    this.fail_reply(&request_id, error.message, Some(chat_id), cx)
                }
            })
            .ok();
        })
        .detach();
    }

    /// The attempt number the next delivery for `request_id` uses.
    fn reply_attempt(&self, request_id: &str) -> u32 {
        self.reply_attempts.get(request_id).copied().unwrap_or(0)
    }

    /// The host rejected the delivery: the retry gets a new delivery id (the
    /// host replays a rejected id as rejected for as long as it is reused).
    /// The unsent intent kept for the retry takes the new id too.
    fn next_reply_attempt(&mut self, request_id: &str) {
        let attempt = self.reply_attempt(request_id) + 1;
        self.reply_attempts.insert(request_id.to_owned(), attempt);
        if let Some(intent) = self.replies.get_mut(request_id).filter(|intent| !intent.sent) {
            intent.operation_id = required_actions::reply_operation_id(
                request_id,
                &intent.message_outcome,
                &intent.note,
                attempt,
            );
        }
    }

    fn fail_reply(
        &mut self,
        request_id: &str,
        message: String,
        chat_id: Option<String>,
        cx: &mut Context<Self>,
    ) {
        self.in_flight.remove(request_id);
        self.error = Some(message);
        self.error_chat = chat_id.filter(|chat| {
            self.open_row(request_id)
                .is_some_and(|row| row.chat_available && row.chat_id == *chat)
        });
        cx.notify();
    }

    /// The resolve half of Reply & resolve: its own operation id, derived
    /// from the reply's.
    fn resolve_reply(&mut self, request_id: String, intent: ReplyIntent, cx: &mut Context<Self>) {
        let operation_id = derive_id(&intent.operation_id, required_actions::REPLY_RESOLVE_ROLE);
        let chat_label = self
            .chats
            .iter()
            .find(|chat| chat.id == intent.chat_id)
            .map(|chat| chat.title.clone())
            .unwrap_or_default();
        let replied = RepliedRequest {
            request_id: request_id.clone(),
            chat_id: intent.chat_id.clone(),
            chat_label,
        };
        self.send_resolve(
            request_id,
            (!intent.note.is_empty()).then_some(intent.note),
            operation_id,
            Some(replied),
            Some(intent.outcome),
            intent.option_id,
            cx,
        );
    }

    /// Send one resolve (the request is already marked in flight).
    #[allow(clippy::too_many_arguments)] // flat parameters; a params struct would reshape every caller
    fn send_resolve(
        &mut self,
        request_id: String,
        note: Option<String>,
        operation_id: String,
        replied: Option<RepliedRequest>,
        outcome: Option<String>,
        option_id: Option<String>,
        cx: &mut Context<Self>,
    ) {
        let values = outcome.as_ref().map(|action| match option_id {
            Some(option_id) => serde_json::json!({ "action": action, "optionId": option_id }),
            None => serde_json::json!({ "action": action }),
        });
        let task = self
            .state
            .read(cx)
            .work_outline_actions()
            .resolve_user_action_request(ResolveUserActionRequestParams {
                outcome,
                values,
                via: Some("card".into()),
                user_action_request_id: request_id.clone(),
                note,
                answer: None,
                operation_id,
            });
        cx.notify();
        cx.spawn(async move |this, cx| {
            let result = task.await;
            this.update(cx, |this, cx| {
                this.in_flight.remove(&request_id);
                match result {
                    Ok(_) => {
                        this.ops.remove(&request_id);
                        this.replies.remove(&request_id);
                        this.reply_attempts.remove(&request_id);
                        if let Some(replied) = replied {
                            this.replied.retain(|r| r.request_id != request_id);
                            this.replied.push(replied);
                            this.reply_notice = true;
                        }
                        if this.resolving.as_deref() == Some(request_id.as_str()) {
                            this.resolving = None;
                            this.note_input
                                .update(cx, |input, cx| input.set_text("", cx));
                        }
                    }
                    Err(error) => {
                        let message = if super::actions::is_unsupported(&error) {
                            "Required Actions aren\u{2019}t available on this host yet".into()
                        } else {
                            error.message
                        };
                        this.error = Some(if replied.is_some() {
                            format!(
                                "Your reply was sent, but the request couldn\u{2019}t be \
                                 resolved: {message}. Retrying only resolves it."
                            )
                        } else {
                            message
                        });
                    }
                }
                cx.notify();
            })
            .ok();
        })
        .detach();
    }

    /// The most recent Reply & resolve of `request_id`, if it happened here.
    fn replied_to(&self, request_id: &str) -> Option<&RepliedRequest> {
        self.replied.iter().find(|r| r.request_id == request_id)
    }

    /// Whether a Reply & resolve finished here (hosts keep the list open so
    /// its Open chat link stays reachable).
    pub(crate) fn has_replied(&self) -> bool {
        !self.replied.is_empty()
    }

    /// Open: the origin Chat when it can be opened; a system request (PR
    /// review sync, no Chat) opens its PR item in details, or the PR itself
    /// once that item is gone; else nothing (the row stays inspectable in
    /// place).
    pub(crate) fn open(&mut self, row: &RequiredActionRow, cx: &mut Context<Self>) {
        if row.chat_available {
            cx.emit(RequiredActionsEvent::OpenChat(row.chat_id.clone()));
        } else if row.system {
            if self.item_exists(&row.space_id, &row.work_item_id) {
                cx.emit(RequiredActionsEvent::OpenItem {
                    space_id: row.space_id.clone(),
                    item_id: row.work_item_id.clone(),
                });
            } else if let Some(url) = &row.pr_url {
                cx.open_url(url);
            }
        }
    }

    fn item_exists(&self, space_id: &str, item_id: &str) -> bool {
        self.spaces.iter().any(|space| {
            space.space_id == space_id
                && space
                    .snapshot
                    .item(item_id)
                    .is_some_and(|item| item.archived_at.is_none())
        })
    }

    /// Whether Open does something for `row`.
    fn can_open(&self, row: &RequiredActionRow) -> bool {
        row.chat_available
            || (row.system
                && (row.pr_url.is_some() || self.item_exists(&row.space_id, &row.work_item_id)))
    }

    // ----------------------------------------------------------------------
    // Rendering
    // ----------------------------------------------------------------------

    fn open_native_answer(&mut self, chat_id: String, mut input: mast_proto::AwaitingInput, window: &mut Window, cx: &mut Context<Self>) {
        for question in &mut input.questions {
            question.options.retain(|label| !mast_proto::is_always_allow_label(label));
        }
        self.native_answer = Some((chat_id, Wizard::new(input.request_id, input.questions)));
        self.native_answer_input.update(cx, |input, cx| input.set_text("", cx));
        if self.native_answer.as_ref().is_some_and(|(_, wizard)| wizard.accepts_typed()) {
            let focus = self.native_answer_input.read(cx).focus_handle(cx);
            window.focus(&focus, cx);
        }
        cx.notify();
    }

    fn advance_native_answer(&mut self, cx: &mut Context<Self>) {
        let Some((chat_id, wizard)) = &mut self.native_answer else { return; };
        if self.in_flight.contains(&wizard.request_id) {
            return;
        }
        let previous_page = wizard.page;
        wizard.set_typed(self.native_answer_input.read(cx).text().to_owned());
        if let WizardStep::Done(answers) = wizard.advance() {
            let (chat_id, request_id) = (chat_id.clone(), wizard.request_id.clone());
            self.submit_native_answer(chat_id, request_id, answers, cx);
        } else if previous_page != wizard.page {
            self.native_answer_input.update(cx, |input, cx| input.set_text("", cx));
        }
        cx.notify();
    }

    fn submit_native_answer(&mut self, chat_id: String, request_id: String, answers: Vec<mast_proto::UserInputAnswer>, cx: &mut Context<Self>) {
        if self.in_flight.contains(&request_id) {
            return;
        }
        let state = self.state.read(cx);
        if !native_answer_supported(state, &chat_id) {
            self.error = Some("Update the worker's engine to answer here.".into());
            cx.notify();
            return;
        }
        let live = live_native_input(state, &chat_id, chrono::Utc::now())
            .is_some_and(|input| input.request_id == request_id);
        if !live {
            self.error = Some("This request is no longer live.".into());
            cx.notify();
            return;
        }
        let Some(engine) = state.engine().cloned() else { return; };
        self.in_flight.insert(request_id.clone());
        self.clear_error();
        let command = mast_doc::SessionCommandPayload::RespondLiveInput { request_id: request_id.clone(), answers };
        let params = serde_json::json!({"chatId": chat_id, "command": command});
        cx.spawn(async move |this, cx| {
            let result = engine.client().call(methods::QUEUE_COMMAND, params).await;
            if result.is_ok() {
                cx.background_executor().timer(Duration::from_secs(2)).await;
            }
            this.update(cx, |this, cx| {
                this.in_flight.remove(&request_id);
                let still_live = live_native_input(this.state.read(cx), &chat_id, chrono::Utc::now())
                    .is_some_and(|input| input.request_id == request_id);
                if !still_live && this.native_answer.as_ref().is_some_and(|(_, wizard)| wizard.request_id == request_id) {
                    this.native_answer = None;
                }
                if let Err(error) = result {
                    this.error = Some(format!("Answer failed: {error}"));
                } else if still_live {
                    this.error = Some("The host has not confirmed the answer yet.".into());
                }
                cx.notify();
            }).ok();
        }).detach();
        cx.notify();
    }

    /// The open answer wizard as (question body, button row): the body
    /// scrolls with the card and only the buttons are pinned.
    fn render_native_answer(&self, row: &NativeInputRow, theme: &Theme, cx: &mut Context<Self>) -> Option<(AnyElement, AnyElement)> {
        let (chat_id, wizard) = self.native_answer.as_ref()?;
        if chat_id != &row.chat_id || wizard.request_id != row.input.request_id {
            return None;
        }
        let question = wizard.current()?;
        let busy = self.in_flight.contains(&wizard.request_id);
        let counter = wizard.counter();
        let prompt = question.question.clone();
        let accepts_typed = wizard.accepts_typed();
        let ready = wizard.page_answerable(self.native_answer_input.read(cx).text());
        let last_page = wizard.page + 1 == wizard.questions.len();
        let can_go_back = wizard.page > 0;
        let id = &wizard.request_id;
        let mut options = div().flex().flex_wrap().gap(px(4.0));
        for (index, label) in question.options.iter().enumerate() {
            let picked = wizard.is_picked(index);
            options = options.child(
                crate::components::outline_action_button(SharedString::from(format!("native-option-{id}-{index}")), "", !busy, picked, theme)
                    .child(SharedString::from(label.clone()))
                    .on_click(cx.listener(move |this, _, _, cx| {
                        if let Some((_, wizard)) = &mut this.native_answer
                            && !this.in_flight.contains(&wizard.request_id)
                        {
                            wizard.select(index);
                            cx.notify();
                        }
                    })),
            );
        }
        let body = div().flex().flex_col().gap(px(4.0))
            .child(crate::markdown::render::plain_text(format!("Question {counter}"), theme))
            .child(crate::markdown::render::plain_text(prompt, theme))
            .child(options)
            .children(accepts_typed.then(|| self.native_answer_input.clone()))
            .into_any_element();
        let buttons = div().flex().gap(px(4.0))
                .children(can_go_back.then(|| Self::button(SharedString::from(format!("native-back-{id}")), "Back", !busy, theme)
                    .on_click(cx.listener(|this, _, _, cx| {
                        if let Some((_, wizard)) = &mut this.native_answer
                            && !this.in_flight.contains(&wizard.request_id)
                        {
                            wizard.set_typed(this.native_answer_input.read(cx).text().to_owned());
                            if wizard.back() {
                                let text = wizard.typed().to_owned();
                                this.native_answer_input.update(cx, |input, cx| input.set_text(text, cx));
                            }
                            cx.notify();
                        }
                    }))))
                .child(Self::button(SharedString::from(format!("native-submit-{id}")), if last_page { "Send answer" } else { "Next" }, !busy && ready, theme)
                    .on_click(cx.listener(|this, _, _, cx| this.advance_native_answer(cx))))
                .child(Self::button(SharedString::from(format!("native-cancel-{id}")), "Cancel", true, theme)
                    .on_click(cx.listener(|this, _, _, cx| { this.native_answer = None; cx.notify(); })))
            .into_any_element();
        Some((body, buttons))
    }

    fn prefill_pending_approval(&mut self, space_id: String, chat_id: String, request_id: String, question: mast_proto::UserInputQuestion, cx: &mut Context<Self>) {
        let question_id = question.id.clone();
        let Some(details) = question.command_approval else { return; };
        let Some(mut rule) = mast_engine::approval_commands::prefill_rule_from_command(&details.command, super::actions::new_operation_id()) else {
            self.error = Some("This command cannot be safely prefilled. Use Space settings to create a rule manually.".into());
            cx.notify();
            return;
        };
        rule.cwd_scope = details.cwd;
        let claude = self.state.read(cx).chats.iter().find(|chat| chat.id == chat_id)
            .and_then(|chat| chat.config.as_ref())
            .is_some_and(|config| config.harness == mast_proto::HarnessId::ClaudeCode);
        if claude {
            rule.harness = mast_proto::work_outline::ApprovalRuleHarness::ClaudeCode;
        }
        self.approval_label_input.update(cx, |input, cx| input.set_text(rule.label.clone(), cx));
        self.approval_prefix_input.update(cx, |input, cx| input.set_text(shell_words::join(&rule.argv_prefix), cx));
        self.approval_draft = Some((space_id, request_id, question_id, rule));
        cx.notify();
    }

    fn save_pending_approval(&mut self, cx: &mut Context<Self>) {
        let Some((space_id, request_id, question_id, mut rule)) = self.approval_draft.clone() else { return; };
        if !self.state.read(cx).sessions.iter().any(|session| session.awaiting_input.as_ref().is_some_and(|input| input.request_id == request_id && input.questions.iter().any(|question| question.id == question_id))) {
            self.error = Some("This approval is no longer pending.".into()); cx.notify(); return;
        }
        rule.label = self.approval_label_input.read(cx).text().trim().to_owned();
        let Ok(prefix) = shell_words::split(self.approval_prefix_input.read(cx).text()) else {
            self.error = Some("The command prefix has an unclosed quote or escape.".into()); cx.notify(); return;
        };
        rule.argv_prefix = prefix;
        rule.enabled = true;
        let task = self.state.read(cx).work_outline_actions().mutate(mast_proto::WorkOutlineMutation::SetApprovalRule(mast_proto::SetApprovalRuleParams {
            space_id, rule, operation_id: super::actions::new_operation_id(),
        edit_environment: false, }));
        cx.spawn(async move |this, cx| {
            let result = task.await;
            this.update(cx, |this, cx| {
                match result { Ok(_) => { this.approval_draft = None; this.error = None; }, Err(error) => this.error = Some(error.message) }
                cx.notify();
            }).ok();
        }).detach();
    }

    fn button(
        id: impl Into<gpui::ElementId>,
        label: &'static str,
        enabled: bool,
        theme: &Theme,
    ) -> gpui::Stateful<gpui::Div> {
        let button = crate::components::outline_action_button(id, label, enabled, false, theme);
        match super::hints::details_button_hint(label) {
            Some((tip, key)) => super::hints::WithHint::hint(button, tip, key),
            None => button,
        }
    }

    /// The primary Reply & resolve button: accent-tinted; when disabled its
    /// tooltip says why.
    fn reply_button(
        id: &str,
        label: &'static str,
        unavailable: Option<&'static str>,
        busy: bool,
        theme: &Theme,
    ) -> gpui::Stateful<gpui::Div> {
        let enabled = unavailable.is_none() && !busy;
        let selector = id.to_owned();
        let tip: SharedString = unavailable
            .unwrap_or("Send your note to the Chat that asked, then resolve (\u{21a9})")
            .into();
        crate::components::outline_action_button(SharedString::from(id.to_owned()), label, enabled, true, theme)
            .debug_selector(move || selector.clone())
            .tooltip(move |_, cx| cx.new(|_| TextTooltip(tip.clone())).into())
    }

    /// A subtle "Open chat" link.
    fn open_chat_link(
        &self,
        selector: String,
        chat_id: String,
        theme: &Theme,
        cx: &mut Context<Self>,
    ) -> gpui::Stateful<gpui::Div> {
        self.open_chat_link_labeled(selector, chat_id, "Open chat", theme, cx)
    }

    fn open_chat_link_labeled(
        &self,
        selector: String,
        chat_id: String,
        label: &'static str,
        theme: &Theme,
        cx: &mut Context<Self>,
    ) -> gpui::Stateful<gpui::Div> {
        let debug = selector.clone();
        div()
            .id(SharedString::from(selector))
            .debug_selector(move || debug)
            .flex_none()
            .cursor_pointer()
            .text_color(theme.text_muted)
            .underline()
            .hover(|el| el.text_color(theme.text))
            .child(label)
            .on_click(cx.listener(move |_, _, _, cx| {
                cx.emit(RequiredActionsEvent::OpenChat(chat_id.clone()))
            }))
    }

    fn chat_open(&self, chat_id: &str) -> bool {
        self.chats
            .iter()
            .any(|chat| chat.id == chat_id && !chat.archived)
    }

    fn render_row(
        &mut self,
        row: RequiredActionRow,
        now: chrono::DateTime<chrono::Utc>,
        theme: &Theme,
        window: &Window,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        if row.directive_review && row.resolution.is_none() {
            return directive_card::render(self, &row, theme, cx);
        }
        let id = row.request_id.clone();
        let open = row.resolution.is_none();
        // A card with a proposal's title but without the marker is a lookalike: Accept stays off.
        let is_rule_proposal = row.rule_proposal || mast_proto::is_reserved_request_text(&row.text);
        let unverified_proposal = is_rule_proposal && !row.rule_proposal;
        // Only the Space's host holds the record of its proposals, so Accept is off elsewhere.
        let host_notice = if row.rule_proposal {
            let state = self.state.read(cx);
            state.local_device_id.as_deref().and_then(|local| {
                let space = state.space_row(&row.space_id).filter(|space| space.device_id != local)?;
                Some(state.devices.iter().find(|device| device.id == space.device_id).map(|device| device.name.clone())
                    .unwrap_or_else(|| "the device that hosts this Space".into()))
            })
        } else {
            None
        };
        let approval_rule = proposed_approval_rule(&row).filter(|_| host_notice.is_none());
        let info_open = open && self.info_visibility.get(&id).copied().unwrap_or(false);
        let resolving = open && self.resolving.as_deref() == Some(id.as_str());
        let busy = self.in_flight.contains(&id);
        let attention = crate::components::outline_request_attention(theme, chips::attention_color(theme));
        let mut relevant_chat_ids = Vec::new();
        if row.kind == mast_proto::work_outline_user_actions::UserActionKind::Handoff {
            let branches: Vec<&str> = row
                .links
                .iter()
                .filter_map(|link| match &link.target {
                    mast_proto::work_outline_user_actions::RequestLinkTarget::Diff {
                        branch: Some(branch),
                    } => Some(branch.as_str()),
                    _ => None,
                })
                .chain(
                    row.facts
                        .iter()
                        .filter(|fact| fact.label.eq_ignore_ascii_case("branch"))
                        .map(|fact| fact.value.trim()),
                )
                .collect();
            let relevant_chats: Vec<String> = {
                let state = self.state.read(cx);
                state
                    .chats
                    .iter()
                    .filter(|chat| {
                        chat.space_id.as_deref() == Some(row.space_id.as_str())
                            && (chat.id == row.chat_id
                                || chat
                                    .branch
                                    .as_deref()
                                    .is_some_and(|branch| branches.contains(&branch)))
                    })
                    .map(|chat| chat.id.clone())
                    .collect()
            };
            relevant_chat_ids = relevant_chats.clone();
            if !branches.is_empty() {
                for chat_id in &relevant_chats {
                    self.ensure_handoff_chat_links(chat_id.clone(), cx);
                }
            }
            let branch_prs: Vec<_> = {
                let state = self.state.read(cx);
                state
                    .chats
                    .iter()
                    .filter(|chat| {
                        chat.space_id.as_deref() == Some(row.space_id.as_str())
                            && chat
                                .branch
                                .as_deref()
                                .is_some_and(|branch| branches.contains(&branch))
                    })
                    .filter_map(|chat| chat.linked_pr_url.as_deref())
                    .filter_map(required_actions::parse_handoff_pr)
                    .collect()
            };
            for pr in branch_prs {
                crate::github::store::request_status(&self.state, &pr, false, cx);
            }
            for pr in relevant_chats
                .iter()
                .filter_map(|id| self.handoff_chat_links.get(id))
                .flat_map(|(_, prs)| prs)
            {
                crate::github::store::request_status(&self.state, pr, false, cx);
            }
            for link in &row.links {
                if let mast_proto::work_outline_user_actions::RequestLinkTarget::Pr { url }
                | mast_proto::work_outline_user_actions::RequestLinkTarget::Url { url } =
                    &link.target
                    && let Some(pr) = required_actions::parse_handoff_pr(url)
                {
                    crate::github::store::request_status(&self.state, &pr, false, cx);
                }
            }
            for fact in &row.facts {
                if (fact.label.eq_ignore_ascii_case("pr")
                    || fact.label.eq_ignore_ascii_case("pull request"))
                    && let Some(pr) = required_actions::parse_handoff_pr(&fact.value)
                {
                    crate::github::store::request_status(&self.state, &pr, false, cx);
                }
            }
        }
        let lifecycle = {
            let state = self.state.read(cx);
            let explicit_pr = row.links.iter().any(|link| match &link.target {
                mast_proto::work_outline_user_actions::RequestLinkTarget::Pr { url }
                | mast_proto::work_outline_user_actions::RequestLinkTarget::Url { url } => {
                    required_actions::parse_handoff_pr(url).is_some()
                }
                _ => false,
            }) || row.facts.iter().any(|fact| {
                (fact.label.eq_ignore_ascii_case("pr")
                    || fact.label.eq_ignore_ascii_case("pull request"))
                    && required_actions::parse_handoff_pr(&fact.value).is_some()
            });
            let mut space_prs: std::collections::HashSet<_> = state
                .chats
                .iter()
                .filter(|chat| relevant_chat_ids.contains(&chat.id))
                .filter_map(|chat| chat.linked_pr_url.as_deref())
                .filter_map(required_actions::parse_handoff_pr)
                .map(|pr| pr.key())
                .collect();
            for chat in state
                .chats
                .iter()
                .filter(|chat| relevant_chat_ids.contains(&chat.id))
            {
                if let Some((_, references)) = self.handoff_chat_links.get(&chat.id) {
                    space_prs.extend(references.iter().map(|pr| pr.key()));
                }
            }
            required_actions::handoff_lifecycle(
                &row,
                state
                    .github
                    .ready_statuses()
                    .filter(|status| explicit_pr || space_prs.contains(&status.pr_ref.key())),
            )
        };
        let age = required_actions::age_label(row.created_at, now);
        let chat_tip: SharedString = if row.system {
            "Raised by the PR review sync (no Chat). It resolves itself once you review, or \
             when the PR is merged, closed, or the request is withdrawn."
                .into()
        } else if row.chat_available {
            format!("Open {}", row.chat_label).into()
        } else {
            "The originating Chat was archived or deleted. The request stays here until you \
             resolve it."
                .into()
        };
        let path_space = row.space_id.clone();
        let path_item = row.work_item_id.clone();
        let mut meta = crate::components::outline_action_metadata(theme)
            .child(
                div()
                    .id(SharedString::from(format!("required-actions-path-{id}")))
                    .min_w_0()
                    .max_w(px(150.0))
                    .truncate()
                    .cursor_pointer()
                    .hover(|el| el.text_color(theme.text))
                    .child(SharedString::from(row.path.clone()))
                    .on_click(cx.listener(move |_, _, _, cx| {
                        cx.emit(RequiredActionsEvent::OpenItem {
                            space_id: path_space.clone(),
                            item_id: path_item.clone(),
                        })
                    })),
            )
            .child(div().flex_none().child("\u{b7}"))
            .child(
                div()
                    .id(SharedString::from(format!("required-actions-chat-{id}")))
                    .debug_selector({
                        let selector = format!("required-actions-chat-{id}");
                        move || selector.clone()
                    })
                    .min_w_0()
                    .max_w(px(120.0))
                    .truncate()
                    .when(!row.chat_available && !row.system, |el| {
                        el.italic().text_color(theme.text_faint)
                    })
                    .child(SharedString::from(row.chat_label.clone()))
                    .tooltip(move |_, cx| cx.new(|_| TextTooltip(chat_tip.clone())).into()),
            )
            .child(div().flex_none().child("\u{b7}"))
            .child(div().flex_none().child(SharedString::from(age)));
        if row.duplicates > 0 {
            meta = meta.child(
                div()
                    .flex_none()
                    .text_color(theme.text_faint)
                    .child(SharedString::from(format!("+{} retried", row.duplicates))),
            );
        }
        let review_artifact =
            if row.kind == mast_proto::work_outline_user_actions::UserActionKind::Review {
                row.links.iter().find_map(|link| match &link.target {
                    mast_proto::work_outline_user_actions::RequestLinkTarget::Artifact { id } => {
                        Some(id.clone())
                    }
                    _ => None,
                })
            } else {
                None
            };
        let can_open = review_artifact.is_some() || self.can_open(&row);
        let pr_link = row.pr_url.clone().filter(|_| row.system).map(|url| {
            let shell = self.shell.clone();
            Self::button(
                SharedString::from(format!("required-actions-view-pr-{id}")),
                "View PR",
                true,
                theme,
            )
            .debug_selector({
                let selector = format!("required-actions-view-pr-{id}");
                move || selector.clone()
            })
            .on_click(crate::github::chip::open_pr(shell, url))
        });
        let actions = open.then(|| {
            let open_row = row.clone();
            let resolve_id = id.clone();
            div()
                .flex()
                .items_center()
                .gap(px(4.0))
                .child(div().flex_1())
                .when(row.info.is_some(), |el| {
                    let toggle = id.clone();
                    el.child(
                        Self::button(
                            SharedString::from(format!("required-actions-info-toggle-{id}")),
                            if info_open { "Hide details" } else { "Details" },
                            true,
                            theme,
                        )
                        .debug_selector({
                            let selector = format!("required-actions-info-toggle-{id}");
                            move || selector.clone()
                        })
                        .on_click(cx.listener(move |this, _, _, cx| {
                            this.info_visibility.insert(toggle.clone(), !info_open);
                            cx.notify();
                        })),
                    )
                })
                .child(
                    Self::button(
                        SharedString::from(format!("required-actions-open-{id}")),
                        "Open",
                        can_open,
                        theme,
                    )
                    .debug_selector({
                        let selector = format!("required-actions-open-{id}");
                        move || selector.clone()
                    })
                    .when(review_artifact.is_some(), |el| {
                        el.bg(theme.accent.opacity(0.15)).text_color(theme.accent)
                    })
                    .on_click(cx.listener(move |this, _, window, cx| {
                        if let Some(artifact_id) = &review_artifact {
                            if let Some(shell) = &this.shell {
                                shell
                                    .update(cx, |shell, cx| {
                                        shell.open_artifact(artifact_id.clone(), window, cx)
                                    })
                                    .ok();
                            }
                        } else {
                            this.open(&open_row, cx);
                        }
                    })),
                )
                .children(pr_link)
                .when_some(row.directive_notice, |el, notice| {
                    let selector = format!("directive-notice-{}-{id}", notice.slug());
                    let (space_id, item_id) = (row.space_id.clone(), row.work_item_id.clone());
                    el.child(
                        Self::button(SharedString::from(selector.clone()), notice.action_label(), !busy, theme)
                            .debug_selector(move || selector.clone())
                            .on_click(cx.listener(move |_, _, _, cx| {
                                let (space_id, item_id) = (space_id.clone(), item_id.clone());
                                cx.emit(RequiredActionsEvent::OpenDirectives { space_id, item_id })
                            })),
                    )
                })
                .when(!resolving, |mut el| {
                    use mast_proto::work_outline_user_actions::UserActionKind;
                    if matches!(
                        row.kind,
                        UserActionKind::Approve | UserActionKind::Review | UserActionKind::Handoff
                    ) {
                        let approve_id = id.clone();
                        let proposed = approval_rule.clone();
                        let proposed_row = row.clone();
                        let can_approve = !busy && (!is_rule_proposal || proposed.is_some());
                        el = el.child(
                            Self::button(
                                SharedString::from(format!("required-actions-approve-{id}")),
                                if row.merged_pr_completion { "Mark done" } else if is_rule_proposal { "Accept rule" } else { "Approve" },
                                can_approve,
                                theme,
                            )
                            .debug_selector({
                                let selector = format!("required-actions-approve-{id}");
                                move || selector.clone()
                            })
                            .on_click(cx.listener(
                                move |this, _, _, cx| {
                                    if !can_approve { return; }
                                    if proposed_row.merged_pr_completion {
                                        this.complete_merged_item(proposed_row.clone(), cx);
                                    } else if let Some(rule) = &proposed {
                                        this.accept_approval_proposal(proposed_row.clone(), rule.clone(), cx);
                                    } else {
                                        this.decide(approve_id.clone(), "approved".into(), String::new(), cx)
                                    }
                                },
                            )),
                        );
                        let decision_id = id.clone();
                        let (label, outcome) = if row.kind == UserActionKind::Approve {
                            ("Decline", "declined")
                        } else {
                            ("Request changes", "changesRequested")
                        };
                        el = el.child(
                            Self::button(
                                SharedString::from(format!("required-actions-decision-{id}")),
                                label,
                                !busy,
                                theme,
                            )
                            .debug_selector({
                                let selector = format!("required-actions-decision-{id}");
                                move || selector.clone()
                            })
                            .on_click(cx.listener(
                                move |this, _, window, cx| {
                                    if !busy {
                                        this.begin_resolve(decision_id.clone(), window, cx);
                                        this.decision = Some(outcome.into());
                                    }
                                },
                            )),
                        );
                    } else if matches!(row.kind, UserActionKind::Ask | UserActionKind::Choose)
                        && !row.system
                    {
                        let reply_id = id.clone();
                        let can_reply = !busy && row.chat_available;
                        el = el.child(
                            Self::button(
                                SharedString::from(format!("required-actions-reply-{id}")),
                                if row.kind == UserActionKind::Choose && !row.options.is_empty() {
                                    "Other…"
                                } else {
                                    "Reply"
                                },
                                !busy && row.chat_available,
                                theme,
                            )
                            .debug_selector({
                                let selector = format!("required-actions-reply-{id}");
                                move || selector.clone()
                            })
                            .on_click(cx.listener(
                                move |this, _, window, cx| {
                                    if can_reply {
                                        this.begin_resolve(reply_id.clone(), window, cx)
                                    }
                                },
                            )),
                        );
                    }
                    let dismiss_id = resolve_id.clone();
                    el.child(
                        Self::button(
                            SharedString::from(format!("required-actions-resolve-{id}")),
                            "Dismiss",
                            !busy,
                            theme,
                        )
                        .debug_selector({
                            let selector = format!("required-actions-resolve-{id}");
                            move || selector.clone()
                        })
                        .on_click(cx.listener(move |this, _, _, cx| {
                            this.decide(dismiss_id.clone(), "dismissed".into(), String::new(), cx)
                        })),
                    )
                })
        });
        let inline_reply = if open
            && !row.system
            && row.chat_available
            && row.kind == mast_proto::work_outline_user_actions::UserActionKind::Ask
            && !resolving
        {
            let input = if let Some(input) = self.reply_inputs.get(&id) {
                input.clone()
            } else {
                let label = format!("Reply to: {}", row.text);
                let input = cx.new(|cx| {
                    ComposerInput::new("Reply…", cx)
                        .with_accessibility_label(label)
                        .with_text_metrics(12.0, 18.0)
                        .with_auto_grow()
                });
                let request_id = id.clone();
                let subscription = cx.subscribe(
                    &input,
                    move |this: &mut Self, input, event, cx| match event {
                        ComposerInputEvent::Submitted | ComposerInputEvent::ModifiedSubmitted => {
                            let note = input
                                .read(cx)
                                .text()
                                .trim()
                                .chars()
                                .take(mast_proto::user_action_limits::MAX_NOTE_CHARS)
                                .collect();
                            this.reply_and_resolve(request_id.clone(), note, cx);
                        }
                        ComposerInputEvent::Edited => cx.notify(),
                        _ => {}
                    },
                );
                self._subscriptions.push(subscription);
                self.reply_inputs.insert(id.clone(), input.clone());
                input
            };
            let request_id = id.clone();
            let submit_selector = format!("required-actions-inline-submit-{id}");
            let note = input.read(cx).text().trim().to_owned();
            let enabled = !busy && !note.is_empty();
            Some(
                div()
                    .flex()
                    .gap(px(4.0))
                    .pl(px(12.0))
                    .child(
                        crate::components::outline_reply_input(input, theme),
                    )
                    .child(
                        Self::button(
                            SharedString::from(submit_selector.clone()),
                            "Send",
                            enabled,
                            theme,
                        )
                        .debug_selector(move || submit_selector.clone())
                        .on_click(cx.listener(move |this, _, _, cx| {
                            if enabled {
                                this.reply_and_resolve(request_id.clone(), note.clone(), cx);
                            }
                        })),
                    ),
            )
        } else {
            None
        };
        // The note scrolls with the card body; only its buttons are pinned.
        let resolve_input = resolving.then(|| {
            crate::components::outline_detail_section(theme)
                .on_key_down(cx.listener(|this, event: &gpui::KeyDownEvent, _, cx| {
                    if event.keystroke.key == "escape" {
                        this.cancel_resolve(cx);
                        cx.stop_propagation();
                    }
                }))
                .child(
                    crate::components::outline_resolve_input(self.note_input.clone(), theme),
                )
        });
        let resolve_form = resolving.then(|| {
                    crate::components::outline_action_row(theme)
                        .when(self.decision.is_some(), |el| {
                            el.child(
                                Self::button(
                                    "required-actions-decision-submit",
                                    "Send decision",
                                    !busy,
                                    theme,
                                )
                                .debug_selector(|| "required-actions-decision-submit".into())
                                .on_click(cx.listener(|this, _, _, cx| this.submit_note(cx))),
                            )
                        })
                        .when(self.decision.is_none() && !row.system, |el| {
                            el.child({
                                let note = self.note_input.read(cx).text().to_owned();
                                let intent = self.replies.get(&id);
                                // A reply already sent only needs its resolve.
                                let sent = intent.is_some_and(|intent| intent.sent);
                                let unavailable = if sent {
                                    None
                                } else {
                                    required_actions::reply_unavailable_reason(&row, &note)
                                };
                                let label = match (busy, sent) {
                                    (true, false) if intent.is_some() => "Sending\u{2026}",
                                    (true, _) => "Resolving\u{2026}",
                                    _ => "Reply & resolve",
                                };
                                let button = Self::reply_button(
                                    "required-actions-reply-submit",
                                    label,
                                    unavailable,
                                    busy,
                                    theme,
                                );
                                if unavailable.is_none() && !busy {
                                    button.on_click(
                                        cx.listener(|this, _, _, cx| this.submit_reply(cx)),
                                    )
                                } else {
                                    button
                                }
                            })
                        })
                        .when(self.decision.is_none(), |el| {
                            el.child(
                                Self::button(
                                    "required-actions-resolve-submit",
                                    "Resolve",
                                    !busy,
                                    theme,
                                )
                                .debug_selector(|| "required-actions-resolve-submit".into())
                                .on_click(cx.listener(|this, _, _, cx| this.submit_resolve(cx))),
                            )
                        })
                        .child(
                            Self::button("required-actions-resolve-cancel", "Cancel", true, theme)
                                .on_click(cx.listener(|this, _, _, cx| this.cancel_resolve(cx))),
                        )
        });
        // Answered by Reply & resolve here: the resolved row links the Chat.
        let replied_chat = self
            .replied_to(&id)
            .filter(|_| row.chat_available)
            .map(|replied| replied.chat_id.clone());
        let resolution = row.resolution.as_ref().map(|resolution| {
            let replied = replied_chat.is_some();
            let answer_chat = resolution.answer.as_ref().map(|a| a.chat_id.clone());
            let mut line = format!(
                "{} {} by {}",
                if replied {
                    "Replied and resolved"
                } else if answer_chat.is_some() {
                    "Answered"
                } else {
                    "Resolved"
                },
                required_actions::age_label(resolution.at, now),
                resolution.by
            );
            if let Some(note) = &resolution.note {
                line.push_str(" \u{b7} ");
                line.push_str(note);
            }
            div()
                .flex()
                .items_start()
                .gap(px(6.0))
                .text_size(crate::typography::ui_rems(10.5))
                .text_color(theme.text_faint)
                .child(div().min_w_0().child(crate::markdown::render::plain_text(line, theme)))
                .when_some(replied_chat.clone(), |el, chat_id| {
                    el.child(self.open_chat_link(
                        format!("required-actions-history-open-chat-{id}"),
                        chat_id,
                        theme,
                        cx,
                    ))
                })
                // The user's own message the answer was quoted from. The chat
                // opens; there is no per-message anchor yet.
                .when_some(
                    answer_chat.filter(|chat_id| self.chat_open(chat_id)),
                    |el, chat_id| {
                        el.child(self.open_chat_link_labeled(
                            format!("required-actions-history-answer-source-{id}"),
                            chat_id,
                            "Open message",
                            theme,
                            cx,
                        ))
                    },
                )
        });
        let selector = if open {
            format!("required-actions-row-{id}")
        } else {
            format!("required-actions-history-row-{id}")
        };
        let choices = if open
            && row.kind == mast_proto::work_outline_user_actions::UserActionKind::Choose
            && !row.options.is_empty()
        {
            let mut choices = div().flex().flex_col().gap(px(4.0)).pl(px(12.0)).py(px(2.0));
            let pick = row.options.iter().position(|option| option.recommended);
            for (index, option) in row.options.iter().enumerate() {
                let request_id = id.clone();
                let option_id = option.id.clone();
                let enabled = !busy && row.chat_available;
                let button_id = format!("required-actions-option-{id}-{index}");
                let card = crate::components::outline_option_card(
                    SharedString::from(button_id),
                    index + 1,
                    option.label.clone(),
                    option.detail.clone(),
                    pick == Some(index),
                    enabled,
                    theme,
                );
                choices = choices.child(card.when(enabled, |el| {
                    el.on_click(cx.listener(move |this, _, _, cx| {
                        this.choose_option(request_id.clone(), option_id.clone(), cx)
                    }))
                }));
            }
            Some(choices)
        } else {
            None
        };
        let keyboard_id = id.clone();
        let keyboard_options = row.options.clone();
        let keyboard_enabled = open
            && !resolving
            && row.kind == mast_proto::work_outline_user_actions::UserActionKind::Choose
            && row.chat_available;
        let choice_focus = if keyboard_enabled && !keyboard_options.is_empty() {
            Some(
                self.choice_focus
                    .entry(id.clone())
                    .or_insert_with(|| cx.focus_handle().tab_stop(true))
                    .clone(),
            )
        } else {
            None
        };
        let artifact_links = self.render_artifact_links(&id, &row, theme, cx);
        let request_links = self.render_request_links(&id, &row, theme, cx);
        let detail = row.info.as_deref().map(|source| {
            let source = link_legacy_artifacts(source);
            let source = proposal_source(source, unverified_proposal, host_notice.as_deref());
            let tree = crate::markdown::parser::parse_full(&source);
            let mut options = crate::markdown::render::RenderOptions::settled(
                format!("required-actions-info-{id}").into(),
            );
            options.body_metrics = Some((13.0, 20.0));
            let shell = self.shell.clone();
            options.link = Some(crate::markdown::render::LinkUi {
                source_session: Some(row.chat_id.clone()),
                handler: std::rc::Rc::new(move |activation, window, cx| {
                    if let Some(shell) = &shell {
                        shell
                            .update(cx, |shell, cx| {
                                shell.open_web_reference(
                                    &activation.target.original,
                                    false,
                                    window,
                                    cx,
                                )
                            })
                            .ok();
                        crate::markdown::render::LinkOutcome::Internal
                    } else {
                        crate::markdown::render::LinkOutcome::Rejected
                    }
                }),
            });
            crate::markdown::render::render_tree(&tree, &options, theme, window, &|_| None)
        });
        let body_selector = format!("required-actions-body-{id}");
        let body_scroll = self.card_scroll.entry(body_selector.clone()).or_default().clone();
        let card = crate::components::needs_card_capped(
            crate::components::outline_required_action_row(SharedString::from(selector), theme),
            theme,
        );
        card
            // The card edge is the status colour of what it asks for.
            .border_l(px(3.0))
            .border_color(crate::status_style::needs_you_edge(row.kind, theme))
            .when_some(choice_focus, |el, focus| el.track_focus(&focus))
            .on_key_down(cx.listener(move |this, event: &gpui::KeyDownEvent, _, cx| {
                if !keyboard_enabled || event.is_held || event.keystroke.modifiers != gpui::Modifiers::default() { return; }
                if let Ok(index) = event.keystroke.key.parse::<usize>()
                    && (1..=9).contains(&index)
                        && let Some(option) = keyboard_options.get(index - 1) {
                            this.choose_option(keyboard_id.clone(), option.id.clone(), cx);
                            cx.stop_propagation();
                        }
            }))
            .child(
                crate::components::needs_card_head(theme)
                .when(open && theme.ui_style.behavior.labels == crate::ui_style::LabelMode::All, |el| {
                    el.child(crate::components::needs_kind_label(format!("{} · {}", required_actions::kind_word(row.kind), row.group.label()), theme).pl(px(18.0)))
                })
                .child(
                    div()
                        .flex()
                        .items_start()
                        .gap(px(6.0))
                        .child(
                            div().debug_selector({
                                let selector = format!("required-actions-kind-{id}-{:?}", row.kind);
                                move || selector.clone()
                            }).child(crate::icons::icon(match row.kind {
                                mast_proto::work_outline_user_actions::UserActionKind::Ask => crate::icons::CHAT_ROUND_LINE,
                                mast_proto::work_outline_user_actions::UserActionKind::Review => crate::icons::EYE,
                                mast_proto::work_outline_user_actions::UserActionKind::Approve => crate::icons::CHECK,
                                mast_proto::work_outline_user_actions::UserActionKind::Choose => crate::icons::CHECKLIST,
                                mast_proto::work_outline_user_actions::UserActionKind::Handoff => crate::icons::GIT_BRANCH,
                                mast_proto::work_outline_user_actions::UserActionKind::Notice => crate::icons::INFO_CIRCLE,
                            })
                                .size(px(12.0))
                                .text_color(if open { attention } else { theme.text_faint })),
                        )
                        .child(
                            crate::components::outline_required_text(format!("required-actions-text-{id}"), row.text.clone(), open, false, theme),
                        )
                        .when_some(lifecycle, |el, lifecycle| el.child(
                            crate::components::outline_required_lifecycle(format!("required-actions-lifecycle-{id}-{lifecycle}"), lifecycle.to_string(), theme)
                        )),
                )
            )
            .child(
                crate::components::needs_card_body(body_selector, &body_scroll, theme)
                .child(div().pl(px(12.0)).child(meta))
                .when_some(choices, |el, choices| el.child(choices))
                .children(row.facts.iter().filter(|fact| row.kind == mast_proto::work_outline_user_actions::UserActionKind::Handoff && (fact.label.eq_ignore_ascii_case("branch") || fact.label.eq_ignore_ascii_case("tests"))).chain(row.facts.iter().filter(|fact| row.kind != mast_proto::work_outline_user_actions::UserActionKind::Handoff || !(fact.label.eq_ignore_ascii_case("branch") || fact.label.eq_ignore_ascii_case("tests")))).map(|fact| {
                    crate::components::outline_required_fact(format!("required-actions-fact-{id}-{}", fact.label), format!("{}: {}", fact.label, fact.value), row.kind == mast_proto::work_outline_user_actions::UserActionKind::Handoff && (fact.label.eq_ignore_ascii_case("branch") || fact.label.eq_ignore_ascii_case("tests")), theme)
                }))
                .when_some(request_links, |el, links| el.child(links))
                .when_some(artifact_links, |el, links| el.child(links))
                .when(info_open, |el| {
                    // The pinned title stays clamped; Details shows the
                    // whole text here, where it scrolls.
                    el.when(open, |el| el.child(div().pl(px(18.0)).child(
                        crate::components::outline_required_text(format!("required-actions-full-text-{id}"), row.text.clone(), open, true, theme),
                    )))
                    .child(
                        crate::components::outline_required_info(format!("required-actions-info-{id}"))
                            .children(detail),
                    )
                })
                .when_some(resolution, |el, line| {
                    el.child(div().pl(px(12.0)).child(line))
                })
                .when_some(resolve_input, |el, input| el.child(div().pl(px(12.0)).child(input)))
            )
            .child(
                crate::components::needs_card_actions_for(&body_scroll, cx.entity_id(), theme)
                .when_some(inline_reply, |el, reply| el.child(reply))
                .when_some(actions, |el, actions| el.child(actions))
                .when_some(resolve_form, |el, form| {
                    el.child(div().pl(px(12.0)).child(form))
                })
            )
            .into_any_element()
    }

    fn render_request_links(
        &self,
        id: &str,
        row: &RequiredActionRow,
        theme: &Theme,
        cx: &mut Context<Self>,
    ) -> Option<AnyElement> {
        use mast_proto::work_outline_user_actions::RequestLinkTarget;
        let mut links = row.links.clone();
        for url in legacy_pr_links(&row.text) {
            if !links.iter().any(|link| matches!(&link.target, RequestLinkTarget::Pr { url: existing } if existing == &url)) {
                links.push(mast_proto::work_outline_user_actions::RequestLink { label: "View PR".into(), target: RequestLinkTarget::Pr { url } });
            }
        }
        if links.is_empty() {
            return None;
        }
        let review_artifact = (row.kind
            == mast_proto::work_outline_user_actions::UserActionKind::Review)
            .then(|| {
                row.links
                    .iter()
                    .position(|link| matches!(link.target, RequestLinkTarget::Artifact { .. }))
            })
            .flatten();
        let buttons = links
            .iter()
            .enumerate()
            .filter(|(index, _)| Some(*index) != review_artifact)
            .map(|(index, link)| {
                let selector = format!("required-actions-link-{id}-{index}");
                let label = link.label.clone();
                let target = link.target.clone();
                let chat_id = row.chat_id.clone();
                crate::components::outline_request_link(SharedString::from(selector), label, theme)
                    .on_click(cx.listener(move |this, _, window, cx| {
                        cx.stop_propagation();
                        if let RequestLinkTarget::Chat { id } = &target {
                            cx.emit(RequiredActionsEvent::OpenChat(id.clone()));
                        } else if let Some(shell) = &this.shell {
                            shell
                                .update(cx, |shell, cx| match &target {
                                    RequestLinkTarget::Artifact { id } => {
                                        shell.open_artifact(id.clone(), window, cx)
                                    }
                                    RequestLinkTarget::File { path, line } => shell
                                        .open_request_file(
                                            chat_id.clone(),
                                            path.clone(),
                                            *line,
                                            window,
                                            cx,
                                        ),
                                    RequestLinkTarget::Diff { branch } => {
                                        shell.open_request_diff(chat_id.clone(), branch.clone(), cx)
                                    }
                                    RequestLinkTarget::Pr { url }
                                    | RequestLinkTarget::Url { url } => {
                                        shell.open_web_reference(url, false, window, cx)
                                    }
                                    RequestLinkTarget::Chat { .. } => {}
                                })
                                .ok();
                        }
                    }))
            });
        Some(
            div()
                .pl(px(12.0))
                .flex()
                .flex_wrap()
                .gap(px(4.0))
                .children(buttons)
                .into_any_element(),
        )
    }

    /// `mast-artifact:` links in a request's text or detail, as chips that
    /// open the Artifact tab.
    fn render_artifact_links(
        &self,
        id: &str,
        row: &RequiredActionRow,
        theme: &Theme,
        cx: &mut Context<Self>,
    ) -> Option<AnyElement> {
        let mut links = mast_proto::artifacts::artifact_links(&link_legacy_artifacts(&row.text));
        for link in mast_proto::artifacts::artifact_links(&link_legacy_artifacts(
            row.info.as_deref().unwrap_or_default(),
        )) {
            if !links.iter().any(|seen| seen.target == link.target) {
                links.push(link);
            }
        }
        if links.is_empty() {
            return None;
        }
        let chips = links.into_iter().enumerate().map(|(ix, link)| {
            let selector = format!("required-actions-artifact-{id}-{ix}");
            let url = format!(
                "{}{}",
                mast_proto::artifacts::ARTIFACT_URL_SCHEME,
                link.target
            );
            let label = if link.label.is_empty() {
                link.target.clone()
            } else {
                link.label.clone()
            };
            crate::components::outline_artifact_link(SharedString::from(selector), label, theme)
                .on_click(cx.listener(move |this, _, window, cx| {
                    cx.stop_propagation();
                    if let Some(shell) = &this.shell {
                        shell
                            .update(cx, |shell, cx| shell.open_artifact_link(&url, window, cx))
                            .ok();
                    }
                }))
        });
        Some(
            div()
                .pl(px(12.0))
                .flex()
                .flex_wrap()
                .gap(px(4.0))
                .children(chips)
                .into_any_element(),
        )
    }

    fn render_instruction_proposal(
        space: &SpaceSnapshot,
        proposal: &mast_proto::WorkItemInstructionProposalView,
        theme: &Theme,
        cx: &mut Context<Self>,
    ) -> gpui::Div {
        use mast_proto::work_outline_user_actions::ProposalAction;
        use required_actions::ProposalReviewTarget;

        let review_target = required_actions::proposal_review_target(&space.snapshot, proposal);
        let scope_label = match &review_target {
            ProposalReviewTarget::Item(item) => item.title.as_str(),
            ProposalReviewTarget::MissingItem => "Unknown item",
            ProposalReviewTarget::SpaceRoot => "Space instructions",
        };
        let target = format!("{} · {scope_label}", space.label);
        let action = match proposal.action {
            ProposalAction::Add => "Add instruction",
            ProposalAction::Edit => "Edit instruction",
            ProposalAction::Remove => "Remove instruction",
        };
        let preview = if proposal.action == ProposalAction::Remove {
            proposal.base_text.as_deref().unwrap_or_default()
        } else {
            &proposal.text
        };
        let preview = preview.lines().map(str::trim).find(|line| !line.is_empty());
        let space_id = space.space_id.clone();
        let item_id = review_target.item_id().to_owned();
        let selector = format!("required-actions-proposal-{}", proposal.id);
        let review = format!("required-actions-proposal-review-{}", proposal.id);
        crate::components::outline_approval_card(selector, theme)
            .child(div().text_color(theme.text).child(action))
            .child(
                div()
                    .debug_selector(|| {
                        format!("required-actions-proposal-target-{}-{target}", proposal.id)
                    })
                    .text_color(theme.text_muted)
                    .child(target),
            )
            .children(preview.map(|line| {
                div()
                    .truncate()
                    .text_color(theme.text)
                    .child(line.to_owned())
            }))
            .child(
                Self::button(
                    SharedString::from(review.clone()),
                    "Review proposals",
                    true,
                    theme,
                )
                .debug_selector(move || review.clone())
                .on_click(cx.listener(move |_, _, _, cx| {
                    cx.emit(RequiredActionsEvent::OpenProposals {
                        space_id: space_id.clone(),
                        item_id: item_id.clone(),
                    });
                })),
            )
    }

    /// The list body: open rows and proposals, then the collapsed history.
    /// The kind filter chips with their counts (R13). Compact offers the
    /// kinds that block a worker; native approvals count as Approvals and
    /// native questions as Asks.
    fn render_filter_strip(&self, open: &[RequiredActionRow], native: &[NativeInputRow], theme: &Theme, cx: &mut Context<Self>) -> gpui::Div {
        let kinds: Vec<_> = open.iter().map(|row| row.kind).collect();
        let filters = Self::offered_filters(theme);
        let current = self.effective_filter(theme);
        let chips = filters.iter().map(|filter| {
            let filter = *filter;
            let native = native.iter().filter(|input| input.shows_under(filter)).count();
            let selector = format!("needs-you-filter-{}", filter.label().replace(' ', "-").to_lowercase());
            crate::components::needs_filter_chip(selector, filter.label(), filter.count(&kinds) + native, current == filter, theme)
                .on_click(cx.listener(move |this, _, _, cx| {
                    this.needs_filter = filter;
                    cx.notify();
                }))
        });
        crate::components::needs_filter_strip(theme)
            .children(chips)
            .when(theme.ui_style.behavior.labels == crate::ui_style::LabelMode::All, |el| {
                el.child(crate::components::key_hint("1–9", "pick an option", theme))
            })
    }

    /// The filters the layout offers: Compact keeps the kinds that block a
    /// worker.
    fn offered_filters(theme: &Theme) -> &'static [required_actions::NeedsFilter] {
        use required_actions::NeedsFilter;
        if theme.ui_style.behavior.side_column { &NeedsFilter::ALL } else { &NeedsFilter::COMPACT }
    }

    /// The filter in force. A filter picked in another layout that this one
    /// does not offer falls back to All, so no hidden chip filters the list.
    fn effective_filter(&self, theme: &Theme) -> required_actions::NeedsFilter {
        if Self::offered_filters(theme).contains(&self.needs_filter) { self.needs_filter } else { required_actions::NeedsFilter::All }
    }

    /// The origin column beside the global list (R13): the chat that asked
    /// the selected (or first) request, its item, model and branch, with
    /// Open chat and Open item. Only in a layout with a side column and when
    /// the surface is wide enough.
    fn render_origin_column(&mut self, open: &[RequiredActionRow], theme: &Theme, cx: &mut Context<Self>) -> Option<Vec<AnyElement>> {
        use crate::components::{glance_row, glance_value, side_card, side_card_note};
        if !(self.global && theme.ui_style.behavior.side_column && self.panel_width >= 760.0) {
            self.origin_tail.release(&self.state, cx);
            return None;
        }
        let filter = self.effective_filter(theme);
        let shown: Vec<&RequiredActionRow> = open.iter().filter(|row| filter.admits(row.kind) && !row.system).collect();
        let row = self
            .selected_request
            .as_ref()
            .and_then(|id| shown.iter().find(|row| &row.request_id == id))
            .or_else(|| shown.first())
            .copied();
        self.origin_tail.retain(|request| open.iter().any(|row| row.request_id == request));
        let Some(row) = row else {
            self.origin_tail.release(&self.state, cx);
            return None;
        };
        let chat = self.chats.iter().find(|chat| chat.id == row.chat_id);
        let guided = theme.ui_style.behavior.labels == crate::ui_style::LabelMode::All;
        let age = required_actions::age_label(row.created_at, chrono::Utc::now());
        let chat_id = row.chat_id.clone();
        let (space_id, item_id) = (row.space_id.clone(), row.work_item_id.clone());
        let mut card = side_card("needs-you-origin", format!("Origin: {}", row.chat_label), theme)
            .child(glance_row("Waiting", theme).child(glance_value(age, false, theme)))
            .child(glance_row("Item", theme).child(glance_value(row.path.clone(), false, theme)))
            .child(glance_row("Model", theme).child(glance_value(chat.and_then(|chat| chat.harness.clone()).unwrap_or_else(|| "—".into()), false, theme)))
            .child(glance_row("Branch", theme).child(glance_value(chat.and_then(|chat| chat.branch.clone()).unwrap_or_else(|| "—".into()), true, theme)));
        // The origin chat's last turns, from a watch on its doc held while
        // this request is selected. Until the watch replays (and for a chat
        // with no turns yet) the chat list's last-message preview stands in.
        let state = self.state.clone();
        let mut turns = if row.chat_available {
            self.origin_tail.turns(&state, &row.request_id, &row.chat_id, cx)
        } else {
            self.origin_tail.release(&state, cx);
            Vec::new()
        };
        if turns.is_empty() {
            turns.extend(
                self.state.read(cx).chats.iter().find(|chat| chat.id == row.chat_id)
                    .and_then(|chat| chat.last_message_preview.clone())
                    .map(|text| text.trim().to_owned())
                    .filter(|text| !text.is_empty())
                    .map(|text| origin_tail::TailTurn { from_user: false, text }),
            );
        }
        if turns.is_empty() {
            if guided {
                card = card.child(side_card_note("The chat has no messages yet.", theme));
            }
        } else {
            if guided {
                card = card.child(side_card_note(if turns.len() > 1 { "Last turns" } else { "Last message" }, theme));
            }
            let speaker = |from_user: bool| if from_user { "You" } else { "Agent" };
            card = card.child(crate::components::origin_tail(
                turns.into_iter().map(|turn| (speaker(turn.from_user), turn.text)).collect(),
                theme,
            ));
        }
        card = card.child(
            div()
                .flex()
                .gap(px(6.0))
                .pt(px(6.0))
                .when(row.chat_available, |el| {
                    el.child(Self::button("needs-you-origin-open-chat", "Open chat", true, theme)
                        .debug_selector(|| "needs-you-origin-open-chat".into())
                        .on_click(cx.listener(move |_, _, _, cx| cx.emit(RequiredActionsEvent::OpenChat(chat_id.clone())))))
                })
                .child(Self::button("needs-you-origin-open-item", "Open item", true, theme)
                    .debug_selector(|| "needs-you-origin-open-item".into())
                    .on_click(cx.listener(move |_, _, _, cx| cx.emit(RequiredActionsEvent::OpenItem { space_id: space_id.clone(), item_id: item_id.clone() })))),
        );
        Some(vec![card.into_any_element()])
    }

    fn render_body(
        &mut self,
        rows: RequiredActionRows,
        pending: Vec<NativeInputRow>,
        theme: &Theme,
        window: &Window,
        cx: &mut Context<Self>,
    ) -> gpui::Div {
        let now = chrono::Utc::now();
        let history_count = rows.resolved.len();
        let mut body = div().flex().flex_col().gap(px(2.0));
        // Keep a card's scroll handle only while its request is listed, so
        // the map does not grow with every request the session has seen.
        let live: std::collections::HashSet<String> = rows
            .open
            .iter()
            .chain(rows.resolved.iter())
            .map(|row| format!("required-actions-body-{}", row.request_id))
            .chain(pending.iter().flat_map(|row| {
                row.input.questions.first().map(|question| format!("approval-body-{}", derive_id(&row.input.request_id, &question.id)))
            }))
            .collect();
        self.card_scroll.retain(|key, _| live.contains(key));
        let proposal_count = if self.global {
            required_actions::pending_instruction_proposals(&self.spaces).count()
        } else {
            0
        };
        if rows.open.is_empty() && pending.is_empty() && proposal_count == 0 {
            body = body.child(
                div()
                    .debug_selector(|| "required-actions-empty".into())
                    .px(px(6.0))
                    .text_size(crate::typography::ui_rems(11.5))
                    .text_color(theme.text_faint)
                    .child("Nothing needs you right now"),
            );
        }
        let filter = self.effective_filter(theme);
        let anything_open = !(rows.open.is_empty() && pending.is_empty() && proposal_count == 0);
        if self.global && (rows.open.len() + pending.len()) > 0 {
            body = body
                .child(self.render_filter_strip(&rows.open, &pending, theme, cx))
                .children(crate::components::explainer(&crate::guided_help::NEEDS_CARD_CAP, theme, cx));
        }
        let pending: Vec<NativeInputRow> = pending.into_iter().filter(|input| input.shows_under(filter)).collect();
        let pending_shown = pending.len();
        let proposal_count = if filter == required_actions::NeedsFilter::All { proposal_count } else { 0 };
        if self.global && !pending.is_empty() {
            body = body.child(group_heading(ActionGroup::Native, pending.len(), theme));
        }
        for row in pending {
            let Some(question) = row.input.questions.first() else { continue; };
            let request_id = &row.input.request_id;
            let chat_id = row.chat_id.clone();
            let id = derive_id(request_id, &question.id);
            let selector = format!("approval-card-{id}");
            let prefill_selector = format!("approval-prefill-{id}");
            let save_selector = format!("approval-save-{id}");
            let worker = row.item.as_ref().map_or_else(|| row.title.clone(), |item| format!("{} · {item}", row.title));
            let command = question.command_approval.as_ref();
            let headline = command.and_then(|details| details.compact_headline());
            let display = match (command, headline) {
                (_, Some(headline)) => headline.to_owned(),
                (Some(details), None) => details.original_command().into_owned(),
                (None, None) => question.question.clone(),
            };
            // R13 card height cap: worker and title stay pinned at the top,
            // the answer buttons at the bottom, and the command scrolls between.
            let body_selector = format!("approval-body-{id}");
            let body_scroll = self.card_scroll.entry(body_selector.clone()).or_default().clone();
            let head = crate::components::needs_card_head(theme)
                .child(div().text_color(theme.text).child(crate::markdown::render::plain_text(worker, theme)))
                .child(div().text_color(theme.text).child(crate::markdown::render::plain_text(question.header.clone(), theme)));
            let mut card_body = crate::components::needs_card_body(body_selector, &body_scroll, theme);
            if command.is_some() {
                let command_id = format!("approval-command-{id}");
                let toggle_id = format!("approval-command-toggle-{id}");
                let expanded = self.info_visibility.get(&toggle_id).copied().unwrap_or(false);
                let overflows = crate::components::needs_command_overflows(&display, theme);
                card_body = card_body
                    .child(crate::components::needs_command_block(command_id, display.clone(), expanded, theme))
                    .when(overflows, |el| el.child(
                        crate::components::needs_command_toggle(toggle_id.clone(), &display, expanded, theme)
                            .on_click(cx.listener(move |this, _, _, cx| {
                                this.info_visibility.insert(toggle_id.clone(), !expanded);
                                cx.notify();
                            })),
                    ));
            } else {
                card_body = card_body.child(div().text_color(theme.text_muted).child(crate::markdown::render::plain_text(display, theme)));
            }
            if let Some(cwd) = command.and_then(|details| details.cwd.as_ref()) {
                card_body = card_body.child(div().text_color(theme.text_muted).child(crate::markdown::render::plain_text(format!("Working directory: {cwd}"), theme)));
            }
            if let Some(reason) = command.and_then(|details| details.review_reason()) {
                card_body = card_body.child(div().text_color(theme.text_muted).child(crate::markdown::render::plain_text(format!("Reason: {reason}"), theme)));
            }
            if let Some(permissions) = command.and_then(|details| details.sandbox_permissions.as_ref()) {
                card_body = card_body.child(div().text_color(theme.text_muted).child(crate::markdown::render::plain_text(format!("Sandbox permissions: {permissions}"), theme)));
            }
            if let Some(details) = command.filter(|_| headline.is_some()) {
                let details_id = format!("approval-command-details-{id}");
                let expanded = self.info_visibility.get(&details_id).copied().unwrap_or(false);
                let raw_id = format!("approval-original-command-{id}");
                card_body = card_body
                    .child(Self::button(SharedString::from(details_id.clone()), if expanded { "Hide original command" } else { "Show original command" }, true, theme)
                        .debug_selector({ let details_id = details_id.clone(); move || details_id.clone() })
                        .on_click(cx.listener(move |this, _, _, cx| {
                            this.info_visibility.insert(details_id.clone(), !expanded);
                            cx.notify();
                        })))
                    .when(expanded, |card| card.child(
                        crate::components::needs_command_block(raw_id, details.original_command().into_owned(), true, theme)));
            }
            let mut actions = crate::components::needs_card_actions_for(&body_scroll, cx.entity_id(), theme);
            let mut buttons_row = div().flex().flex_wrap().gap(px(4.0));
            let supported = native_answer_supported(self.state.read(cx), &row.chat_id);
            let busy = self.in_flight.contains(request_id);
            if supported && let [question] = row.input.questions.as_slice()
                && question.is_approval()
                && !question.allow_custom && !question.multi_select
                && question.options.iter().any(|label| label == "Yes")
                && question.options.iter().any(|label| label == "No")
            {
                let buttons = [("Yes", "Allow once"), ("No", "Deny")].into_iter().filter(|(label, _)| {
                    *label == "No" || question.approval_scope == Some(mast_proto::ApprovalScope::Visible)
                }).map(|(label, title)| {
                    let chat_id = row.chat_id.clone();
                    let request_id = request_id.clone();
                    let question_id = question.id.clone();
                    let selector = format!("native-answer-{id}-{label}");
                    Self::button(SharedString::from(selector.clone()), title, !busy, theme)
                        .role(gpui::Role::Button)
                        .aria_label(title)
                        .debug_selector(move || selector.clone())
                        .on_click(cx.listener(move |this, _, _, cx| this.submit_native_answer(chat_id.clone(), request_id.clone(),
                            vec![mast_proto::UserInputAnswer { question_id: question_id.clone(), labels: vec![label.into()] }], cx)))
                });
                buttons_row = buttons_row.children(buttons);
            } else if supported && !row.input.questions.iter().any(mast_proto::UserInputQuestion::is_approval) {
                if let Some((question, answer)) = self.render_native_answer(&row, theme, cx) {
                    card_body = card_body.child(question);
                    actions = actions.child(answer);
                } else {
                    let chat_id = row.chat_id.clone();
                    let input = row.input.clone();
                    let selector = format!("native-answer-{id}");
                    buttons_row = buttons_row.child(Self::button(SharedString::from(selector.clone()), "Answer", !busy, theme)
                        .debug_selector(move || selector.clone())
                        .on_click(cx.listener(move |this, _, window, cx| this.open_native_answer(chat_id.clone(), input.clone(), window, cx))));
                }
            }
            if question.command_approval.is_some() && matches!(question.header.as_str(), "Approve command" | "Approve command (subagent)") {
                let rule_space = row.space_id.clone();
                let rule_chat = row.chat_id.clone();
                let rule_request = request_id.clone();
                let rule_question = question.clone();
                buttons_row = buttons_row.child(Self::button(SharedString::from(format!("approval-prefill-{id}")), "Always allow commands like this…", true, theme)
                    .debug_selector(move || prefill_selector.clone())
                    .on_click(cx.listener(move |this, _, _, cx| this.prefill_pending_approval(rule_space.clone(), rule_chat.clone(), rule_request.clone(), rule_question.clone(), cx))));
            }
            buttons_row = buttons_row.child(Self::button(SharedString::from(format!("approval-open-{id}")), "Open chat", true, theme)
                .on_click(cx.listener(move |_, _, _, cx| cx.emit(RequiredActionsEvent::OpenChat(chat_id.clone())))));
            if self.approval_draft.as_ref().is_some_and(|(_, draft_request, draft_question, _)| draft_request == request_id && draft_question == &question.id) {
                let cwd = self.approval_draft.as_ref().and_then(|(_, _, _, rule)| rule.cwd_scope.clone()).unwrap_or_else(|| "Any permitted directory".into());
                card_body = card_body.child(div().text_color(theme.text_muted).child(SharedString::from(format!("Scope: {cwd}"))))
                    .child(self.approval_label_input.clone()).child(self.approval_prefix_input.clone());
                // The rule's Save and Cancel join the pinned actions so a
                // scrolled body never hides them.
                actions = actions.child(div().flex().gap(px(4.0))
                    .child(Self::button(SharedString::from(format!("approval-save-{id}")), "Save and enable", true, theme)
                        .debug_selector(move || save_selector.clone())
                        .on_click(cx.listener(|this, _, _, cx| this.save_pending_approval(cx))))
                    .child(Self::button(SharedString::from(format!("approval-cancel-{id}")), "Cancel", true, theme)
                        .on_click(cx.listener(|this, _, _, cx| { this.approval_draft = None; cx.notify(); }))));
            }
            actions = actions.child(buttons_row);
            let card = crate::components::needs_card_capped(
                crate::components::outline_approval_card(selector.clone(), theme)
                    .id(SharedString::from(selector))
                    .role(gpui::Role::Group)
                    .aria_label("Approval request"),
                theme,
            )
            .child(head)
            .child(card_body)
            .child(actions);
            body = body.child(card);
        }
        // Grouped Blocking → Ready to merge → FYI (rows arrive sorted that
        // way); a heading with its count opens each group that has rows.
        let mut group: Option<NeedsGroup> = None;
        self.single_open = rows.open.len() == 1;
        for row in &rows.resolved {
            self.info_visibility.remove(&row.request_id);
        }
        let mut open_rows = rows.open;
        open_rows.retain(|row| filter.admits(row.kind));
        // Requests are open but the filter leaves none: say so rather than
        // show a blank list.
        if anything_open && open_rows.is_empty() && pending_shown == 0 && proposal_count == 0 {
            body = body.child(
                div()
                    .debug_selector(|| "required-actions-filter-empty".into())
                    .px(px(6.0))
                    .text_size(crate::typography::ui_rems(11.5))
                    .text_color(theme.text_faint)
                    .child(SharedString::from(format!("Nothing under {}; pick All to see the rest", filter.label()))),
            );
        }
        if let Some(id) = &self.selected_request
            && let Some(index) = open_rows.iter().position(|row| &row.request_id == id) {
                let selected = open_rows.remove(index);
                if self.global {
                    body = body.child(group_heading(ActionGroup::Selected, 1, theme));
                }
                body = body.child(self.render_row(selected, now, theme, window, cx));
            }
        let counts: Vec<usize> = NeedsGroup::ALL
            .iter()
            .map(|g| rows_in_group(&open_rows, *g))
            .collect();
        for row in open_rows {
            if group != Some(row.group) {
                group = Some(row.group);
                let count = counts[NeedsGroup::ALL
                    .iter()
                    .position(|g| *g == row.group)
                    .unwrap_or(0)];
                body = body.child(group_heading(ActionGroup::Request(row.group), count, theme));
                // Guided: what each group means, on the Needs you page.
                if self.global {
                    let explainer = match row.group {
                        NeedsGroup::Blocking => &crate::guided_help::NEEDS_BLOCKING,
                        NeedsGroup::ReadyToMerge => &crate::guided_help::NEEDS_READY,
                        NeedsGroup::Fyi => &crate::guided_help::NEEDS_NOTICES,
                    };
                    body = body.children(crate::components::explainer(explainer, theme, cx));
                }
            }
            body = body.child(self.render_row(row, now, theme, window, cx));
        }
        if proposal_count > 0 {
            body = body.child(group_heading(ActionGroup::Proposals, proposal_count, theme));
            for (space, proposal) in required_actions::pending_instruction_proposals(&self.spaces) {
                body = body.child(Self::render_instruction_proposal(
                    space, proposal, theme, cx,
                ));
            }
        }
        if let Some(replied) = self
            .replied
            .last()
            .filter(|replied| self.reply_notice && self.chat_open(&replied.chat_id))
        {
            let label = if replied.chat_label.is_empty() {
                "Reply sent to the Chat".to_owned()
            } else {
                format!("Reply sent to {}", replied.chat_label)
            };
            body = body.child(
                div()
                    .debug_selector(|| "required-actions-replied".into())
                    .px(px(6.0))
                    .flex()
                    .items_center()
                    .gap(px(4.0))
                    .min_w_0()
                    .text_size(crate::typography::ui_rems(10.5))
                    .text_color(theme.text_faint)
                    .child(div().min_w_0().truncate().child(SharedString::from(label)))
                    .child(div().flex_none().child("\u{b7}"))
                    .child(self.open_chat_link(
                        "required-actions-replied-open-chat".into(),
                        replied.chat_id.clone(),
                        theme,
                        cx,
                    )),
            );
        }
        if history_count > 0 {
            body = body.child(
                div()
                    .id("required-actions-history-toggle")
                    .debug_selector(|| "required-actions-history-toggle".into())
                    .mt(px(4.0))
                    .flex()
                    .items_center()
                    .gap(px(4.0))
                    .cursor_pointer()
                    .text_size(crate::typography::ui_rems(10.5))
                    .text_color(theme.text_muted)
                    .hover(|el| el.text_color(theme.text))
                    .child(
                        crate::icons::icon(if self.history_open {
                            crate::icons::ALT_ARROW_DOWN
                        } else {
                            crate::icons::ALT_ARROW_RIGHT
                        })
                        .size(px(10.0))
                        .text_color(theme.text_muted),
                    )
                    .child(SharedString::from(format!("Resolved ({history_count})")))
                    .on_click(cx.listener(|this, _, _, cx| {
                        this.history_open = !this.history_open;
                        cx.notify();
                    })),
            );
            if self.history_open {
                for row in rows.resolved {
                    body = body.child(self.render_row(row, now, theme, window, cx));
                }
            }
        }
        if let Some(error) = self.error.clone() {
            let error_chat = self
                .error_chat
                .clone()
                .filter(|chat_id| self.chat_open(chat_id));
            body = body.child(
                div()
                    .debug_selector(|| "required-actions-error".into())
                    .px(px(6.0))
                    .flex()
                    .flex_col()
                    .gap(px(2.0))
                    .text_size(crate::typography::ui_rems(11.0))
                    .text_color(theme.warning)
                    .child(SharedString::from(error))
                    .when_some(error_chat, |el, chat_id| {
                        el.child(self.open_chat_link(
                            "required-actions-error-open-chat".into(),
                            chat_id,
                            theme,
                            cx,
                        ))
                    }),
            );
        }
        body
    }
}

fn legacy_pr_links(source: &str) -> Vec<String> {
    source
        .split_whitespace()
        .filter_map(|word| {
            let start = word.find("https://github.com/")?;
            let url =
                word[start..].trim_end_matches(['.', ',', ')', ']', '>']);
            let path = url.strip_prefix("https://github.com/")?;
            let parts: Vec<_> = path.split('/').collect();
            (parts.len() == 4
                && !parts[0].is_empty()
                && !parts[1].is_empty()
                && parts[2] == "pull"
                && !parts[3].is_empty()
                && parts[3].bytes().all(|b| b.is_ascii_digit()))
            .then(|| url.to_owned())
        })
        .collect()
}

/// Turn bare artifact ids into Markdown links; existing Markdown targets stay intact.
fn link_legacy_artifacts(source: &str) -> String {
    const SCHEME: &str = "mast-artifact:";
    let mut result = String::new();
    let mut rest = source;
    while let Some(index) = rest.find(SCHEME) {
        let (before, tail) = rest.split_at(index);
        result.push_str(before);
        let id = tail.get(SCHEME.len()..SCHEME.len() + 32);
        if !before.ends_with('(') && id.is_some_and(mast_proto::artifacts::is_artifact_id) {
            let target = &tail[..SCHEME.len() + 32];
            result.push_str(&format!("[{target}]({target})"));
            rest = &tail[target.len()..];
        } else {
            result.push_str(SCHEME);
            rest = &tail[SCHEME.len()..];
        }
    }
    result.push_str(rest);
    result
}

fn rows_in_group(rows: &[RequiredActionRow], group: NeedsGroup) -> usize {
    rows.iter().filter(|row| row.group == group).count()
}

enum ActionGroup {
    Native,
    Selected,
    Request(NeedsGroup),
    Proposals,
}

/// "Blocking · 2" over a run of rows.
fn group_heading(group: ActionGroup, count: usize, theme: &Theme) -> gpui::Div {
    let attention = chips::attention_color(theme);
    let (label, displayed, color) = match group {
        ActionGroup::Native => ("Awaiting input", "Awaiting input", attention),
        ActionGroup::Selected => ("Selected request", "Selected request", attention),
        ActionGroup::Request(group) => (
            group.label(),
            group.heading(),
            match group {
                NeedsGroup::Blocking => attention,
                NeedsGroup::ReadyToMerge => theme.success,
                NeedsGroup::Fyi => theme.text_muted,
            },
        ),
        ActionGroup::Proposals => ("Proposed instructions", "Proposed instructions", attention),
    };
    crate::components::outline_needs_heading(label, displayed, count, color, theme)
}

impl Render for RequiredActionsList {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = Theme::of(cx).clone();
        self.watch_directive_focus(window, cx);
        let rows = self.rows();
        self.prune_directive_cards(&rows.open);
        let pending =
            pending_native_inputs(self.state.read(cx), &self.spaces, &self.chats, &self.scope);
        if !self.global {
            return div()
                .id("required-actions-list")
                .debug_selector(|| "required-actions-list".into())
                .child(self.render_body(rows, pending, &theme, window, cx));
        }
        let count = required_actions::needs_you_count(&self.spaces, pending.len());
        let close = crate::components::outline_required_close(&theme)
            .on_click(cx.listener(|_, _, _, cx| cx.emit(RequiredActionsEvent::Close)));
        crate::components::outline_required_panel(&theme)
            .track_focus(&self.focus)
            .on_key_down(cx.listener(|this, event: &gpui::KeyDownEvent, _, cx| {
                if event.keystroke.key != "escape" {
                    return;
                }
                if this.resolving.is_some() {
                    this.cancel_resolve(cx);
                } else {
                    cx.emit(RequiredActionsEvent::Close);
                }
                cx.stop_propagation();
            }))
            .child(
                crate::components::outline_required_header(count, chips::attention_color(&theme), &theme)
                    .child(close),
            )
            .child({
                let origin = self.render_origin_column(&rows.open, &theme, cx);
                let body = self.render_body(rows, pending, &theme, window, cx).into_any_element();
                crate::components::outline_required_body(&theme).track_scroll(&self.scroll).child(match origin {
                    Some(origin) => crate::components::page_with_side_column(vec![body], origin, &theme).into_any_element(),
                    None => body,
                })
            })
            .children(crate::components::learn_strip(&crate::guided_help::NEEDS_YOU, &theme, cx))
    }
}

#[cfg(test)]
mod link_tests {
    use super::{legacy_pr_links, link_legacy_artifacts};

    #[test]
    fn legacy_references_are_linked_without_rewriting_markdown_links() {
        let id = "0123456789abcdef0123456789abcdef";
        let source = format!("See mast-artifact:{id} and [plan](mast-artifact:{id})");
        let linked = link_legacy_artifacts(&source);
        assert!(linked.contains(&format!("[mast-artifact:{id}](mast-artifact:{id})")));
        assert!(linked.contains(&format!("[plan](mast-artifact:{id})")));
        assert_eq!(
            legacy_pr_links("Review https://github.com/acme/repo/pull/123."),
            ["https://github.com/acme/repo/pull/123"]
        );
        let tree = crate::markdown::parser::parse_full(&format!("**Review** {linked}"));
        assert!(!tree.blocks.is_empty());
    }
}

#[cfg(test)]
mod proposal_source_tests {
    use super::proposal_source;

    #[test]
    fn a_card_for_a_remote_space_names_the_host_and_a_local_or_lookalike_card_is_otherwise_plain() {
        let remote = proposal_source("rule", false, Some("Desktop"));
        assert!(remote.starts_with("**Accept this rule on Desktop.**") && remote.ends_with("\n\nrule"), "{remote}");
        assert_eq!(proposal_source("rule", false, None), "rule", "the host's own card has no notice");
        // A lookalike is refused outright, whatever device shows it.
        let lookalike = proposal_source("rule", true, Some("Desktop"));
        assert!(lookalike.contains("cannot be accepted") && !lookalike.contains("Desktop"), "{lookalike}");
    }
}

#[cfg(test)]
mod native_filter_tests {
    use super::*;
    use required_actions::NeedsFilter;

    fn native(approval: bool) -> NativeInputRow {
        NativeInputRow {
            space_id: "s1".into(),
            chat_id: "c1".into(),
            title: "Chat".into(),
            item: None,
            input: mast_proto::AwaitingInput {
                request_id: "r".into(),
                questions: vec![mast_proto::UserInputQuestion {
                    id: "q".into(),
                    header: "Header".into(),
                    question: "Question?".into(),
                    options: vec!["Yes".into(), "No".into()],
                    multi_select: false,
                    allow_custom: false,
                    approval_scope: approval.then_some(mast_proto::ApprovalScope::Visible),
                    command_approval: None,
                    permission: None,
                }],
            },
        }
    }

    #[test]
    fn native_approvals_count_under_approvals_and_questions_under_asks() {
        let (approval, question) = (native(true), native(false));
        for filter in NeedsFilter::ALL {
            let expect = |approval: bool| match filter {
                NeedsFilter::All => true,
                NeedsFilter::Asks => !approval,
                NeedsFilter::Approvals => approval,
                _ => false,
            };
            assert_eq!(approval.shows_under(filter), expect(true), "approval under {filter:?}");
            assert_eq!(question.shows_under(filter), expect(false), "question under {filter:?}");
        }
    }
}
