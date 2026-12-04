//! The chat header (breadcrumb, title, chips, attention badges), its hover
//! context card, and the side panel's sticky "Item" tab. All three read one
//! [`ChatItemFacts`] sheet, so they cannot disagree.
//!
//! Hover and pin state is Shell-local and only notifies when the card's
//! visibility actually changes; nothing here takes focus (the composer keeps
//! the keyboard), and the facts come from the same state slices the old header
//! already read, so the Shell's observer gating stays as it was.
use super::*;
use crate::components::shell_parts::section_label;

use crate::chat_item::{CardTimer, ChatItemFacts, FactsInput, ItemSection, ManagerFacts, PathSegment, facts};
use mast_proto::HarnessId;
use crate::manager_models::{CatalogState, fallback_add_choices, harness_label, selectable_harnesses, worker_model_choices};
use crate::work_outline::details_panel::{ChainEdit, edit_fallback_chain, fallback_chain_lines, hand_off_log_lines};
use crate::work_outline::hints::{HintKey, WithHint};
use crate::work_outline::model::OutlineChat;
use crate::work_outline::required_actions::{RequestScope, SpaceSnapshot};
use crate::work_outline::required_actions_view::{RequiredActionsEvent, RequiredActionsList};

/// Height of the breadcrumb/title row the new header adds above the chips; the
/// transcript's top fade clears it.
pub(super) const CHAT_HEADER_TITLE_ROW_CLEARANCE: f32 = 28.0;
/// The same with the breadcrumb stacked above the title.
pub(super) const CHAT_HEADER_STACKED_CLEARANCE: f32 = 44.0;
/// Chips shown for the chat; the card and the tab carry the rest.
const CARD_WIDTH: f32 = 520.0;
/// Rows of children listed before "+N more".
const CHILD_ROWS: usize = 8;

/// An engine error as one short line for a settings row: its first non-empty
/// line, at most 160 characters.
fn short_error(error: &str) -> String {
    const MAX: usize = 160;
    let line = error.lines().map(str::trim).find(|line| !line.is_empty()).unwrap_or_default();
    match line.char_indices().nth(MAX - 3) {
        Some((end, _)) if line.chars().count() > MAX => format!("{}...", &line[..end]),
        _ => line.to_owned(),
    }
}

/// Chip colouring: plain, dimmed (branch), amber (state drift) or link (blue
/// border and icon, the PR and ticket chips).
#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum ChipTone {
    Plain,
    Dim,
    Warn,
    Link,
}

/// Border and text colours per chip tone, all theme tokens.
pub(super) fn chip_palette(theme: &Theme, tone: ChipTone) -> (gpui::Hsla, gpui::Hsla) {
    match tone {
        ChipTone::Plain => (theme.border_strong, theme.text),
        ChipTone::Dim => (theme.border, theme.text_muted),
        ChipTone::Warn => (theme.warning, theme.warning),
        ChipTone::Link => (theme.accent, theme.text),
    }
}

/// The icon that leads each section label.
fn section_icon(name: &str) -> &'static str {
    match name {
        "path" => crate::icons::FOLDER_WITH_FILES,
        "instructions" => crate::icons::DOCUMENT,
        "runs-in" => crate::icons::TERMINAL,
        "model" => crate::icons::BOT,
        "account" => crate::icons::KEY_MINIMALISTIC,
        "links" => crate::icons::PULL_REQUEST,
        "needs-you" => crate::icons::BELL,
        "plan" => crate::icons::CHECKLIST,
        "children" => crate::icons::LIST,
        "wakes" => crate::icons::BELL,
        "subagents" | "manager" => crate::icons::BOT,
        "work-item" => crate::icons::PLUS,
        _ => crate::icons::TAG,
    }
}

/// The Item tab's chip: "Chat" while the Details tab leads the strip.
pub(super) fn item_tab_label(details_present: bool) -> &'static str {
    if details_present { "Chat" } else { "Item" }
}

/// Every chat as the work-outline components read it.
pub(super) fn outline_chats(state: &AppState) -> Vec<OutlineChat> {
    let now = chrono::Utc::now();
    state
        .chats
        .iter()
        .map(|chat| OutlineChat {
            id: chat.id.clone(),
            space_id: chat.space_id.clone(),
            parent_chat_id: chat.parent_chat_id.clone(),
            title: chat
                .title
                .clone()
                .unwrap_or_else(|| "New session".to_owned()),
            status: state.display_status_for(chat, now),
            archived: chat.archived,
            stale: false,
            branch: chat.branch.clone(),
            harness: None,
            pr_number: None,
            visible: !crate::state::chat_hidden_by_standing_role(chat),
            activity: chat
                .last_message_at
                .unwrap_or(chat.created_at)
                .timestamp_millis(),
            launch_role: chat.launch_role,
            tool_failures: state
                .session_for(&chat.id)
                .and_then(|s| s.last_turn_tool_failures.clone()),
        })
        .collect()
}

/// `ItemNeeds::key.0` of the Mast Manager's list (never a Space id).
const MAST_MANAGER_NEEDS_KEY: &str = "\u{0}mast-manager";

/// The loaded snapshots of `ids`, in that order.
fn space_snapshots(state: &AppState, ids: &[&str]) -> Vec<SpaceSnapshot> {
    ids.iter()
        .filter_map(|id| {
            let snapshot = state.work_outline(id).snapshot()?.clone();
            Some(SpaceSnapshot {
                space_id: (*id).to_owned(),
                label: state.space_row(id).map(|space| space.display_name().to_owned()).unwrap_or_default(),
                snapshot,
            })
        })
        .collect()
}

/// Every Space this device syncs, in display order (peer-hosted ones too).
pub(super) fn all_space_snapshots(state: &AppState) -> Vec<SpaceSnapshot> {
    let ids: Vec<String> = state.spaces_sorted().into_iter().map(|space| space.id.clone()).collect();
    space_snapshots(state, &ids.iter().map(String::as_str).collect::<Vec<_>>())
}

/// The Item tab's embedded Needs-you list (the Details panel's Required
/// Actions component, scoped to the chat's item and everything below it).
pub(super) struct ItemNeeds {
    key: (String, String),
    list: Entity<RequiredActionsList>,
    _subscription: Subscription,
}

/// Where a section list renders: the tab (full) or the hover card (condensed).
#[derive(Clone, Copy, PartialEq, Eq)]
enum Surface {
    Tab,
    Card,
}

impl Surface {
    fn prefix(self) -> &'static str {
        match self {
            Self::Tab => "chat-item",
            Self::Card => "chat-item-card",
        }
    }
}

impl Shell {
    /// The selected chat's fact sheet (never fetches; the header-link cache is
    /// filled by `ensure_chat_header_links`).
    pub(super) fn chat_item_facts(&self, chat_id: &str, cx: &App) -> Option<ChatItemFacts> {
        let state = self.state.read(cx);
        let chat = state.chats.iter().find(|chat| chat.id == chat_id)?;
        let space = chat.space_id.as_deref().and_then(|id| state.space_row(id));
        let snapshot = chat
            .space_id
            .as_deref()
            .and_then(|id| state.work_outline(id).snapshot().cloned());
        let artifacts = chat
            .space_id
            .as_deref()
            .and_then(|id| state.artifacts().snapshot(id).cloned());
        let links = self
            .chat_header_links
            .get(chat_id)
            .and_then(|entry| entry.status.as_ref())
            .map(crate::chat_metadata::HeaderLinks::from_status);
        let mut facts = facts(&FactsInput {
            chat,
            checkout_target: state.selected_chat_diff_target(chat_id),
            space_path: space.map(|space| space.path.as_str()),
            account: state.chat_account_badge(chat_id),
            links: links.as_ref(),
            snapshot: snapshot.as_deref(),
            artifacts: artifacts.as_deref(),
        });
        // The PR cache is fresher than the chat-link sweep: overlay title and
        // status from it (read-only; `ensure_item_pr_statuses` fetches).
        for pr in &mut facts.prs {
            if let Some(entry) = pr
                .pull_request_ref()
                .and_then(|pr_ref| state.github.status(&pr_ref))
                && let crate::github::store::PrEntry::Ready {
                    status, partial, ..
                } = entry
            {
                pr.apply_summary(status, *partial);
            }
        }
        Some(facts)
    }

    /// Ask the existing PR status fetch for every linked PR that is not
    /// cached (or is stale). Never notifies; the chat redraws when the PR's
    /// entry changes (the shell fingerprint covers the PR cache).
    fn ensure_item_pr_statuses(&self, facts: &ChatItemFacts, cx: &mut App) {
        for pr_ref in facts.prs.iter().filter_map(|pr| pr.pull_request_ref()) {
            crate::github::store::request_status(&self.state, &pr_ref, false, cx);
        }
    }

    // ----------------------------------------------------------------------
    // Hover card state
    // ----------------------------------------------------------------------

    fn run_card_timer(&mut self, timer: Option<CardTimer>, cx: &mut Context<Self>) {
        let Some(timer) = timer else {
            return;
        };
        cx.spawn(async move |this, cx| {
            cx.background_executor()
                .timer(Duration::from_millis(timer.delay_ms()))
                .await;
            this.update(cx, |this, cx| {
                if this.chat_item_card.fire(timer) {
                    cx.notify();
                }
            })
            .ok();
        })
        .detach();
    }

    fn chat_item_header_hover(&mut self, on: bool, cx: &mut Context<Self>) {
        let timer = self.chat_item_card.header_hover(on);
        self.run_card_timer(timer, cx);
    }

    fn chat_item_card_hover(&mut self, on: bool, cx: &mut Context<Self>) {
        let timer = self.chat_item_card.card_hover(on);
        self.run_card_timer(timer, cx);
    }

    /// ⌥⌘I: pin the context card open, or release it.
    pub(crate) fn toggle_chat_item_card_pin(&mut self, cx: &mut Context<Self>) {
        if self.state.read(cx).selected_chat.is_none() {
            return;
        }
        self.chat_item_card.toggle_pin();
        cx.notify();
    }

    /// Whether the side panel is currently open on the Item tab.
    pub(crate) fn item_tab_open(&self, cx: &App) -> bool {
        self.right_pane_open(cx) && self.resolved_right_active(cx) == RightSurface::Item
    }

    /// Toggle the side panel's Item tab: close if already open and active,
    /// otherwise open it.
    pub(crate) fn toggle_item_tab(&mut self, cx: &mut Context<Self>) {
        if self.item_tab_open(cx) {
            self.set_surfaces_open(false, cx);
        } else {
            self.open_item_tab(cx);
        }
    }

    /// Open the side panel on its Item tab (opening the panel if needed).
    pub(crate) fn open_item_tab(&mut self, cx: &mut Context<Self>) {
        if self.active_chat.is_empty() {
            return;
        }
        self.leave_overview_for_chat(cx);
        self.set_surfaces_open(true, cx);
        self.set_right_active(RightSurface::Item, cx);
        let mut review_chats = vec![self.active_chat.clone()];
        if let Some(facts) = self.chat_item_facts(&self.active_chat, cx)
            && let Some(item) = facts.item
        {
            let state = self.state.read(cx);
            let load = state.work_outline(&item.space_id);
            let chats = load.snapshot().and_then(|snapshot| snapshot.items.iter().find(|row| row.id == item.item_id)).map(|item| item.chat_ids.clone()).unwrap_or_default();
            for chat in &chats {
                if !review_chats.contains(chat) { review_chats.push(chat.clone()); }
            }
        }
        for chat_id in review_chats { self.load_branch_review_target(chat_id, cx); }
        self.chat_item_card.dismiss();
        cx.notify();
    }

    // ----------------------------------------------------------------------
    // Header
    // ----------------------------------------------------------------------

    /// Metadata floating immediately under the overlaid titlebar: a trimmed
    /// clickable breadcrumb, the title, the attention badges, and one chip row
    /// (model, account, branch, PR, ticket). Participates in the column's flex
    /// sizing so wrapping chips never collide with the composer below.
    pub(super) fn render_chat_header_metadata(
        &mut self,
        theme: &Theme,
        cx: &mut Context<Self>,
    ) -> Option<AnyElement> {
        #[cfg(feature = "startup-bench")]
        let _render_span = crate::startup_measurement::MeasurementSpan::new("chat_header");
        let chat_id = self.state.read(cx).selected_chat.clone()?;
        self.ensure_chat_header_links(chat_id.clone(), cx);
        if self.chat_item_card_chat != chat_id {
            self.chat_item_card_chat = chat_id.clone();
            self.chat_item_card.dismiss();
        }
        let facts = self.chat_item_facts(&chat_id, cx)?;
        self.ensure_item_pr_statuses(&facts, cx);
        let card = self
            .chat_item_card
            .visible()
            .then(|| self.render_item_card(&facts, theme, cx));
        let crumbs = self.render_header_breadcrumb(&facts, theme, cx);
        let badges = self.render_header_badges(&facts, theme, cx);
        let admin_badge = self.render_admin_badge(&chat_id, "chat-header", theme, cx);
        let chips = self.render_header_chips(&facts, theme, cx);
        let scheduled_history = self.state.read(cx).selected_chat_row().and_then(|c| c.scheduled_task_info.clone()).map(|t| {
            let task_id = t.task_id.clone();
            popover::btn_ghost(theme, "Run history", "scheduled-session-history")
                .id("scheduled-session-history")
                .on_click(cx.listener(move |this, _, _, cx| this.open_scheduled_tasks(Some(task_id.clone()), cx)))
                .into_any_element()
        });

        let scheduled_latest = {
            let state=self.state.read(cx);
            state.selected_chat_row().and_then(|selected|selected.scheduled_task_info.as_ref().and_then(|task| {
                state.chats.iter().filter(|c|c.device_id==selected.device_id&&c.scheduled_task_info.as_ref().is_some_and(|t|t.task_id==task.task_id))
                    .max_by_key(|c|mast_proto::task_chat_order(c)).filter(|c|c.id!=selected.id).map(|c|c.id.clone())
            })).map(|latest|popover::btn_ghost(theme,"Latest run","scheduled-latest-run").id("scheduled-latest-run")
                .on_click(cx.listener(move|this,_,_,cx|{this.state.update(cx,|s,cx|s.select_chat(Some(latest.clone()),cx));cx.notify();})).into_any_element())
        };
        let menu_chat_id = chat_id.clone();
        let title = crate::components::shell_parts::chat_header_title(theme, facts.title.clone());
        let stacked = crumbs.is_some();
        self.chat_header_extra_clearance = if stacked {
            CHAT_HEADER_STACKED_CLEARANCE
        } else {
            CHAT_HEADER_TITLE_ROW_CLEARANCE
        };
        Some(
            crate::components::shell_parts::chat_header_frame(theme)
                .on_hover(cx.listener(|this, hovered: &bool, _, cx| {
                    this.chat_item_header_hover(*hovered, cx)
                }))
                // Looking at the header must never move the keyboard off the
                // composer.
                .on_mouse_down(gpui::MouseButton::Left, |_, window, _| {
                    window.prevent_default()
                })
                .child(
                    div()
                        .flex()
                        .items_center()
                        .gap(px(8.0))
                        .min_w_0()
                        .child(
                            div()
                                .flex_1()
                                .min_w_0()
                                .flex()
                                .flex_col()
                                .when_some(crumbs, |col, crumbs| col.child(crumbs))
                                .child(title),
                        )
                        .children(scheduled_latest)
                        .children(scheduled_history)
                        .children(admin_badge)
                        .children(badges)
                        .child(crate::components::shell_parts::chat_header_menu(theme)
                            .on_mouse_down(gpui::MouseButton::Left, cx.listener(move |this, event: &gpui::MouseDownEvent, _, cx| {
                                let closeable = crate::chat_closeout::is_closeout_candidate(this.state.read(cx).chats.iter()
                                    .find(|chat| chat.id == menu_chat_id).and_then(|chat| chat.cwd.as_deref()));
                                this.chat_menu.open(ChatMenuState { chat_id: menu_chat_id.clone(), position: event.position, page: ChatMenuPage::Root, closeable });
                                this.load_branch_review_target(menu_chat_id.clone(), cx);
                                cx.notify();
                            }))),
                )
                .child(chips)
                .children(card)
                .into_any_element(),
        )
    }

    fn render_header_breadcrumb(
        &mut self,
        facts: &ChatItemFacts,
        theme: &Theme,
        cx: &mut Context<Self>,
    ) -> Option<AnyElement> {
        let item = facts.item.as_ref()?;
        let (trimmed, segments) = item.trimmed_path(2);
        let full: SharedString = item
            .path
            .iter()
            .map(|segment| segment.title.as_str())
            .collect::<Vec<_>>()
            .join(" \u{203a} ")
            .into();
        let mut row = crate::components::shell_parts::breadcrumb_frame(theme)
            .tooltip(move |_, cx| cx.new(|_| SurfaceTabTooltip { text: full.clone() }).into());
        if trimmed {
            row = row.child(
                div()
                    .text_color(theme.text_faint)
                    .child("\u{2026} \u{203a}"),
            );
        }
        let last = segments.len().saturating_sub(1);
        for (ix, segment) in segments.iter().enumerate() {
            let space_id = item.space_id.clone();
            let item_id = segment.id.clone();
            if ix > 0 {
                row = row.child(div().text_color(theme.text_faint).child("\u{203a}"));
            }
            row = row.child(
                crate::components::shell_parts::breadcrumb_segment(theme, ix, segment.title.clone(), ix == last)
                    .on_click(cx.listener(move |this, _, window, cx| {
                        this.reveal_work_item_in_outline(&space_id, &item_id, window, cx)
                    })),
            );
        }
        Some(row.into_any_element())
    }

    fn render_header_badges(
        &mut self,
        facts: &ChatItemFacts,
        theme: &Theme,
        cx: &mut Context<Self>,
    ) -> Vec<AnyElement> {
        let Some(item) = facts.item.as_ref() else {
            return Vec::new();
        };
        let badge = |id: &'static str, glyph: &'static str, count: usize, color: gpui::Hsla| {
            crate::components::shell_parts::header_attention_badge(theme, id, glyph, count, color)
                .on_click(cx.listener(|this, _, _, cx| this.open_item_tab(cx)))
        };
        let mut out = Vec::new();
        let attention = item.attention_count();
        if attention > 0 {
            out.push(
                badge(
                    "chat-header-badge-attention",
                    "\u{26a0}",
                    attention,
                    theme.warning,
                )
                .hint(
                    "Open actions or changed instructions \u{2014} open the Item tab",
                    HintKey::None,
                )
                .into_any_element(),
            );
        }
        let questions = item.question_count();
        if questions > 0 {
            out.push(
                badge(
                    "chat-header-badge-questions",
                    "\u{25cf}",
                    questions,
                    theme.accent,
                )
                .hint(
                    "Unanswered plan questions \u{2014} open the Item tab",
                    HintKey::None,
                )
                .into_any_element(),
            );
        }
        out
    }

    fn render_header_chips(
        &mut self,
        facts: &ChatItemFacts,
        theme: &Theme,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let chip = |key: String,
                    icon_path: &'static str,
                    tone: ChipTone,
                    label: String,
                    tooltip: String,
                    url: Option<String>| {
            let tooltip: SharedString = tooltip.into();
            let is_model = key == "model";
            let id: SharedString = format!("chat-header-chip-{key}").into();
            let selector = id.to_string();
            let icon_selector = format!("{selector}-icon");
            let clickable = url.is_some();
            let (border, text) = chip_palette(theme, tone);
            crate::components::shell_parts::chat_header_chip(
                id,
                selector,
                theme,
                border,
                text,
                is_model && tone == ChipTone::Plain,
            )
            .when(clickable, |chip| {
                chip.cursor_pointer()
                    .hover(|chip| chip.bg(theme.element_hover))
            })
            .child(
                div()
                    .debug_selector(move || icon_selector.clone())
                    .flex_none()
                    .child(crate::icons::icon(icon_path).size(px(11.0)).text_color(
                        crate::components::shell_parts::chat_header_chip_icon_color(
                            theme,
                            text,
                            is_model && tone == ChipTone::Plain,
                            tone == ChipTone::Link,
                        ),
                    )),
            )
            .child({
                let label_selector = format!("chat-header-label-{key}:{label}");
                div()
                    .debug_selector(move || label_selector.clone())
                    .min_w_0()
                    .truncate()
                    .child(SharedString::from(label))
            })
            .tooltip(move |_, cx| {
                cx.new(|_| SurfaceTabTooltip {
                    text: tooltip.clone(),
                })
                .into()
            })
            .when_some(url, |chip, url| {
                chip.on_click(cx.listener(move |this, _, window, cx| {
                    let external = window.modifiers().secondary();
                    this.open_web_reference(&url, external, window, cx)
                }))
            })
        };
        let mut row = div()
            .debug_selector(|| "chat-header-chips".into())
            .w_full()
            .min_w_0()
            .flex()
            .flex_wrap()
            .items_center()
            .gap(px(4.0));
        // The model chip turns amber when the run used another model than
        // the one configured.
        let model_drift = facts.model.ran && facts.model.configured.is_some();
        row = row.child(chip(
            "model".into(),
            crate::icons::BOT,
            if model_drift {
                ChipTone::Warn
            } else {
                ChipTone::Plain
            },
            facts.model.chip(),
            facts.model.tooltip.clone(),
            None,
        ));
        if let Some(account) = &facts.account {
            row = row.child(chip(
                "account".into(),
                crate::icons::KEY_MINIMALISTIC,
                ChipTone::Plain,
                account.clone(),
                format!("Agent account: {account}"),
                None,
            ));
        }
        if let Some(branch) = &facts.branch {
            row = row.child(chip(
                "branch".into(),
                crate::icons::GIT_BRANCH,
                ChipTone::Dim,
                branch.clone(),
                format!("Branch: {branch}"),
                None,
            ));
        }
        for (ix, pr) in facts.prs.iter().enumerate() {
            let label = if pr.number > 0 {
                format!("PR #{}", pr.number)
            } else {
                "Pull request".into()
            };
            let tooltip = pr.title.clone().unwrap_or_else(|| pr.url.clone());
            let url = (!pr.url.is_empty()).then(|| pr.url.clone());
            row = row.child(chip(
                format!("pr-{ix}"),
                crate::icons::PULL_REQUEST,
                ChipTone::Link,
                label,
                tooltip,
                url,
            ));
        }
        if let Some(ticket) = &facts.ticket {
            row = row.child(chip(
                "ticket".into(),
                crate::icons::TAG,
                ChipTone::Link,
                ticket.identifier.clone(),
                ticket
                    .title
                    .clone()
                    .unwrap_or_else(|| ticket.identifier.clone()),
                ticket.url.clone(),
            ));
        }
        for review in &facts.reviews {
            let id = review.artifact_id.clone();
            let selector = format!("chat-header-review-{id}");
            row = row.child(
                crate::components::shell_parts::review_chip(theme, selector)
                    .child(crate::icons::icon(crate::icons::DOCUMENT).size(px(11.0)))
                    .child(SharedString::from(review.title.clone()))
                    .on_click(cx.listener(move |this, _, window, cx| {
                        this.open_artifact(id.clone(), window, cx);
                    })),
            );
        }
        let job_wait = self.state.read(cx).session_for(&facts.chat_id).and_then(|session| session.job_wait.clone());
        if let Some(wait) = job_wait {
            let label = crate::status_style::job_wait_label(&wait, chrono::Utc::now().timestamp_millis());
            let tooltip = format!(
                "Waiting on background job {} on {}. The chat is woken when it finishes; it is not stalled.",
                wait.name, wait.host
            );
            row = row.child(chip("job-wait".into(), crate::icons::BOT, ChipTone::Warn, label, tooltip, None));
        }
        if let Some(activity) = self.render_session_activity(&facts.chat_id, theme, cx) {
            row = row.child(activity);
        }
        row.into_any_element()
    }

    pub(super) fn close_session_activity_menu(&mut self, cx: &mut Context<Self>) {
        if self.session_activity_menu.begin_close() {
            popover::reap_popup(cx, |shell: &mut Self| &mut shell.session_activity_menu);
            cx.notify();
        }
    }

    fn render_session_activity(
        &mut self,
        chat_id: &str,
        theme: &Theme,
        cx: &mut Context<Self>,
    ) -> Option<AnyElement> {
        let activity = self.state.read(cx).running_activity(chat_id);
        let multiple = activity.len() > 1;
        if self
            .session_activity_menu
            .get()
            .is_some_and(|owner| owner != chat_id)
            || !multiple
        {
            self.session_activity_menu = Default::default();
        }
        let first = activity.first()?;
        let label = if multiple {
            format!("{} running", activity.len())
        } else {
            format!(
                "Running: {}",
                first.title.lines().next().unwrap_or("process")
            )
        };
        let tooltip: SharedString = if multiple {
            "Running agents and processes".to_owned()
        } else {
            first.title.clone()
        }
        .into();
        let open = first.open.clone();
        let owner = chat_id.to_owned();
        let mut pill = crate::components::shell_parts::chat_header_chip(
            "chat-header-chip-activity".into(),
            "chat-header-chip-activity".into(),
            theme,
            theme.border_strong,
            theme.text,
            false,
        )
        .relative()
        .max_w(px(300.0))
        .when(multiple || open.is_some(), |pill| {
            pill.cursor_pointer().hover(|pill| pill.bg(theme.element_hover))
        })
        .child(crate::components::shell_parts::activity_indicator(
            crate::status_style::Status::Working,
            "session-activity-status".into(),
            theme,
            cx.entity_id(),
            cx,
        ))
        .child(div().min_w_0().truncate().child(SharedString::from(label)))
        .when(multiple, |pill| {
            pill.child(crate::icons::icon(crate::icons::ALT_ARROW_DOWN).size(px(11.0)))
        })
        .tooltip(move |_, cx| {
            cx.new(|_| SurfaceTabTooltip {
                text: tooltip.clone(),
            })
            .into()
        })
        .on_mouse_down(
            MouseButton::Left,
            cx.listener(|this, _, _, _| this.session_activity_menu.note_trigger_press()),
        )
        .on_click(cx.listener(move |this, _, _, cx| {
            if multiple {
                if this.session_activity_menu.take_press_was_open() {
                    this.close_session_activity_menu(cx);
                } else {
                    this.session_activity_menu.open(owner.clone());
                }
                cx.notify();
            } else if let Some(open) = &open {
                this.handle_transcript_event(open, cx);
            }
        }));
        if self.session_activity_menu.get().is_some() {
            let popup_theme = theme.for_popup();
            let mut menu = popover::popover_card(&popup_theme)
                .w(px(360.0))
                .max_h(px(320.0))
                .id("session-activity-menu")
                .overflow_y_scroll()
                .debug_selector(|| "session-activity-menu".into())
                .on_mouse_down_out(
                    cx.listener(|this, _, _, cx| this.close_session_activity_menu(cx)),
                )
                .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
                .on_click(|_, _, cx| cx.stop_propagation());
            for item in activity {
                let open = item.open;
                let tooltip: SharedString = item.title.clone().into();
                let selector = format!("session-activity-{}", item.id);
                menu = menu.child(
                    popover::menu_row(&popup_theme, false, format!("session-activity-{}", item.id))
                        .id(SharedString::from(format!("session-activity-{}", item.id)))
                        .debug_selector(move || selector.clone())
                        .child(
                            crate::icons::icon(if open.is_some() {
                                crate::icons::BOT
                            } else {
                                crate::icons::TERMINAL
                            })
                            .size(px(14.0)),
                        )
                        .child(
                            div()
                                .flex_1()
                                .min_w_0()
                                .truncate()
                                .child(SharedString::from(item.title)),
                        )
                        .tooltip(move |_, cx| {
                            cx.new(|_| SurfaceTabTooltip {
                                text: tooltip.clone(),
                            })
                            .into()
                        })
                        .on_click(cx.listener(move |this, _, _, cx| {
                            if let Some(open) = &open {
                                this.close_session_activity_menu(cx);
                                this.handle_transcript_event(open, cx);
                            }
                            cx.stop_propagation();
                        })),
                );
            }
            pill = pill.child(popover::anchored_menu_below(
                "session-activity-popover",
                menu.into_any_element(),
                self.session_activity_menu.closing_since(),
            ));
        }
        Some(pill.into_any_element())
    }

    // ----------------------------------------------------------------------
    // Hover card
    // ----------------------------------------------------------------------

    fn render_item_card(
        &mut self,
        facts: &ChatItemFacts,
        theme: &Theme,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let pinned = self.chat_item_card.pinned();
        let body = self.render_item_sections(facts, Surface::Card, theme, cx);
        crate::components::shell_parts::item_hover_card(theme, CARD_WIDTH)
            .on_hover(
                cx.listener(|this, hovered: &bool, _, cx| this.chat_item_card_hover(*hovered, cx)),
            )
            .on_mouse_down(gpui::MouseButton::Left, |_, window, _| {
                window.prevent_default()
            })
            .child(body)
            .child(
                crate::components::shell_parts::item_card_footer(theme, pinned),
            )
            .into_any_element()
    }

    // ----------------------------------------------------------------------
    // Item tab
    // ----------------------------------------------------------------------

    /// The sticky first chip of the right pane's tab strip.
    pub(super) fn render_item_tab_chip(&mut self, cx: &mut Context<Self>) -> AnyElement {
        let theme = Theme::of(cx).clone();
        let active = self.resolved_right_active(cx) == RightSurface::Item;
        let needs_you = self
            .chat_item_facts(&self.active_chat.clone(), cx)
            .and_then(|facts| facts.item)
            .is_some_and(|item| item.attention_count() + item.question_count() > 0);
        // "Chat" while the Details tab leads the strip.
        let label = item_tab_label(self.details_tab_present(cx));
        crate::components::shell_parts::panel_tab(&theme, "right-surface-item-tab", label, label.into(), active)
            .on_click(cx.listener(|this, _, _, cx| {
                cx.stop_propagation();
                this.set_right_active(RightSurface::Item, cx);
            }))
            .when(needs_you, |el| {
                el.child(
                    div()
                        .debug_selector(|| "right-surface-item-dot".into())
                        .child(crate::status_style::indicator_for_theme(crate::status_style::Status::Waiting, &theme)),
                )
            })
            .into_any_element()
    }

    /// The Item tab's body: path, the Needs-you block, the team roll-up, then
    /// one-line accordion rows that expand in place.
    pub(super) fn render_item_tab(&mut self, cx: &mut Context<Self>) -> AnyElement {
        let theme = Theme::of(cx).clone();
        let chat_id = self.active_chat.clone();
        let Some(facts) = self.chat_item_facts(&chat_id, cx) else {
            return div().size_full().into_any_element();
        };
        self.ensure_item_pr_statuses(&facts, cx);
        let body = self.render_item_tab_sections(&facts, &theme, cx);
        let focus = self.team_panel_focus(cx);
        self.panel_root("chat-item-tab", focus, body, cx)
    }

    /// The Needs-you list for `(space, item)`, created on first use and fed
    /// from the current state.
    fn item_needs_list(
        &mut self,
        space_id: &str,
        item_id: &str,
        cx: &mut Context<Self>,
    ) -> Entity<RequiredActionsList> {
        let key = (space_id.to_owned(), item_id.to_owned());
        let scope = RequestScope::Subtree { space_id: key.0.clone(), item_id: key.1.clone() };
        self.needs_list(key, scope, false, cx)
    }

    /// The Mast Manager's Needs-you list: every Space this device syncs (or
    /// the one `scope` picks), with the source line on each row.
    fn mast_manager_needs_list(
        &mut self,
        chat_id: &str,
        scope: RequestScope,
        cx: &mut Context<Self>,
    ) -> Entity<RequiredActionsList> {
        self.needs_list((MAST_MANAGER_NEEDS_KEY.to_owned(), chat_id.to_owned()), scope, true, cx)
    }

    fn needs_list(
        &mut self,
        key: (String, String),
        scope: RequestScope,
        all_spaces: bool,
        cx: &mut Context<Self>,
    ) -> Entity<RequiredActionsList> {
        let list = match &self.item_needs {
            Some(needs) if needs.key == key => {
                let list = needs.list.clone();
                list.update(cx, |list, _| list.scope = scope);
                list
            }
            _ => {
                let state = self.state.clone();
                let list = cx.new(|cx| {
                    let mut list = RequiredActionsList::new(state, scope, false, cx);
                    list.all_spaces = all_spaces;
                    list
                });
                let weak = cx.weak_entity();
                list.update(cx, |list, _| list.shell = Some(weak));
                let subscription = cx.subscribe(&list, |this, _, event, cx| match event {
                    RequiredActionsEvent::OpenChat(chat_id) => this.open_chat(chat_id.clone(), cx),
                    RequiredActionsEvent::OpenItem { space_id, item_id } => {
                        this.open_work_item_in_overview(space_id.clone(), item_id.clone(), cx)
                    }
                    RequiredActionsEvent::OpenDirectiveDiff { space_id, item_id } => {
                        this.open_directive_diff(space_id.clone(), item_id.clone(), cx)
                    }
                    RequiredActionsEvent::OpenDirectives { space_id, item_id } => {
                        this.open_work_item_in_overview(space_id.clone(), item_id.clone(), cx)
                    }
                    RequiredActionsEvent::OpenProposals { .. } | RequiredActionsEvent::Close => {}
                });
                self.item_needs = Some(ItemNeeds {
                    key: key.clone(),
                    list: list.clone(),
                    _subscription: subscription,
                });
                list
            }
        };
        let (spaces, chats) = {
            let state = self.state.read(cx);
            let spaces = if all_spaces { all_space_snapshots(state) } else { space_snapshots(state, &[key.0.as_str()]) };
            let chats = outline_chats(state);
            (spaces, chats)
        };
        list.update(cx, |list, _| {
            list.set_data(spaces, std::sync::Arc::new(chats))
        });
        list
    }

    /// One accordion row: icon, label, a one-line summary and a chevron; the
    /// `body` shows only while the row is open.
    #[allow(clippy::too_many_arguments)] // flat parameters; a params struct would reshape every caller
    pub(super) fn item_accordion(
        &mut self,
        name: &'static str,
        label: &'static str,
        summary: String,
        warn: bool,
        body: Option<AnyElement>,
        theme: &Theme,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let open = self.item_tab_open.contains(name);
        let selector = format!("chat-item-{name}");
        div()
            .debug_selector(move || selector.clone())
            .flex()
            .flex_col()
            .gap(px(4.0))
            .child(
                crate::components::shell_parts::item_accordion_header(theme, name, label, summary, warn, open, section_icon(name))
                    .on_click(cx.listener(move |this, _, _, cx| {
                        if !this.item_tab_open.remove(name) {
                            this.item_tab_open.insert(name);
                        }
                        cx.notify();
                    })),
            )
            .when(open, |el| {
                el.children(body.map(|body| div().pl(px(15.0)).child(body)))
            })
            .into_any_element()
    }

    /// The chat's running subagents, one row each; a click does what the
    /// spawn chip does. `None` while nothing runs.
    fn render_item_tab_subagents(
        &mut self,
        chat_id: &str,
        theme: &Theme,
        cx: &mut Context<Self>,
    ) -> Option<AnyElement> {
        let running = self.state.read(cx).running_subagents(chat_id);
        if running.is_empty() {
            return None;
        }
        let status = crate::status_style::Status::Working;
        let color = crate::status_style::status_style(status, theme.appearance).color;
        let mut block = crate::components::linear_parts::team_column(theme, true)
            .debug_selector(|| "chat-item-subagents".into())
            .child(section_label(
                theme,
                section_icon("subagents"),
                "Running subagents",
                "chat-item-subagents-icon".into(),
            ));
        for subagent in running {
            let doc_id = subagent.doc_id;
            let indicator = crate::components::shell_parts::activity_indicator(
                status,
                format!("chat-item-subagent-status-{doc_id}"),
                theme,
                cx.entity_id(),
                cx,
            );
            let open = subagent.open;
            block = block.child(
                crate::components::shell_parts::worker_row(theme, format!("chat-item-subagent-{doc_id}"))
                    .on_click(cx.listener(move |this, _, _, cx| this.handle_transcript_event(&open, cx)))
                    .child(
                        crate::components::linear_parts::team_worker_header(theme)
                            .child(div().flex_none().child(indicator))
                            .child(crate::components::shell_parts::worker_title(theme, subagent.title))
                            .child(crate::components::shell_parts::worker_metadata(theme, "running".into(), color)),
                    ),
            );
        }
        Some(block.into_any_element())
    }

    /// The project Manager's read-only switch, worker model and hand-off log.
    /// They write through the same user-only setters as the Details panel.
    pub(super) fn render_item_tab_manager(
        &mut self,
        item: &ItemSection,
        manager: &ManagerFacts,
        theme: &Theme,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let muted = |value: String| crate::components::shell_parts::panel_text(theme, value, true);
        let item_id = item.item_id.clone();
        // A clicked setting draws at once; the stored one takes over when the
        // watch frame carries it, the edit was refused, or its grace ran out.
        let revision = self.state.read(cx).work_outline(&item.space_id).snapshot().map_or(0, |snapshot| snapshot.revision);
        self.manager_pending.settle(&item_id, manager.role.as_ref(), revision, std::time::Instant::now());
        let settings = self.manager_pending.effective(&item_id, manager.role.as_ref());
        let read_only = settings.read_only;
        // Models come from each harness's own catalog, listed by the device
        // that owns the project's Space; only the harness shown is loaded.
        let target = self.state.read(cx).space_row(&item.space_id).map(|space| space.device_id.clone());
        let viewed = self.manager_models.viewed(&item_id, settings.worker_model.as_ref());
        let default_harness = crate::manager_models::harness_of(&mast_proto::default_manager_worker_model().harness);
        for harness in [Some(viewed), default_harness, Some(HarnessId::ClaudeCode)].into_iter().flatten() {
            self.ensure_manager_models(&target, harness, false, cx);
        }
        let mut harnesses = div().debug_selector(|| "chat-item-manager-worker-harness".into()).flex().flex_wrap().gap(px(4.0));
        for (ix, harness) in selectable_harnesses().into_iter().enumerate() {
            let item_id = item_id.clone();
            let selector = format!("chat-item-manager-worker-harness:{}", harness_label(harness));
            harnesses = harnesses.child(
                crate::components::outline_destination_choice(100 + ix, harness_label(harness).to_owned(), harness == viewed, theme)
                    .debug_selector(move || selector.clone())
                    .on_click(cx.listener(move |this, _, _, cx| this.show_manager_worker_harness(&item_id, harness, cx))),
            );
        }
        let models = &self.manager_models;
        let rows = worker_model_choices(settings.worker_model.as_ref(), viewed, |harness| models.models(&target, harness));
        let mut choices = div().flex().flex_wrap().gap(px(4.0));
        for (ix, (label, value, selected)) in rows.into_iter().enumerate() {
            let item_id = item_id.clone();
            let selector_label = label.clone();
            choices = choices.child(
                crate::components::outline_destination_choice(1000 + ix, label, selected, theme)
                    .debug_selector(move || format!("chat-item-manager-worker-model:{selector_label}"))
                    .on_click(cx.listener(move |this, _, _, cx| {
                        // Choosing a model keeps the harness it was picked on in view.
                        this.manager_models.view(&item_id, viewed);
                        this.set_manager_worker_model(&item_id, value.clone(), cx)
                    })),
            );
        }
        // A catalog can run to hundreds of models: the chips scroll in a box.
        let choices = div()
            .id(SharedString::from(format!("chat-item-manager-worker-model-list:{item_id}:{viewed:?}")))
            .max_h(px(200.0))
            .overflow_y_scroll()
            .child(choices);
        let catalog_note = match self.manager_models.state(&target, viewed) {
            Some(CatalogState::Failed(error)) => {
                let retry_target = target.clone();
                Some(
                    div()
                        .debug_selector(|| "chat-item-manager-worker-model-error".into())
                        .flex()
                        .items_center()
                        .gap(px(6.0))
                        .child(muted(format!("Could not list {} models: {}", harness_label(viewed), short_error(error))))
                        .child(
                            crate::work_outline::hints::details_button("chat-item-manager-worker-model-retry", "Retry", theme)
                                .debug_selector(|| "chat-item-manager-worker-model-retry".into())
                                .on_click(cx.listener(move |this, _, _, cx| this.retry_manager_models(&retry_target, viewed, cx))),
                        ),
                )
            }
            Some(CatalogState::Loading) | None => Some(
                div().debug_selector(|| "chat-item-manager-worker-model-loading".into()).child(muted(format!("Loading {} models...", harness_label(viewed)))),
            ),
            Some(CatalogState::Ready(_)) => None,
        };
        let chain = settings.fallback_chain;
        let mut chain_rows = div().debug_selector(|| "chat-item-manager-fallback".into()).flex().flex_col().gap(px(2.0));
        if chain.is_empty() {
            chain_rows = chain_rows.child(muted("No fallback entries. A Manager out of credits stays stopped.".into()));
        }
        for (ix, line) in fallback_chain_lines(&chain).into_iter().enumerate() {
            let (up, down, remove) = (chain.clone(), chain.clone(), chain.clone());
            let (up_id, down_id, remove_id) = (item_id.clone(), item_id.clone(), item_id.clone());
            let selector = format!("chat-item-manager-fallback-row:{line}");
            chain_rows = chain_rows.child(
                div()
                    .debug_selector(move || selector.clone())
                    .flex()
                    .items_center()
                    .gap(px(6.0))
                    .child(muted(line))
                    .child(
                        crate::work_outline::hints::details_button(("chat-item-manager-fallback-up", ix), "Up", theme)
                            .on_click(cx.listener(move |this, _, _, cx| this.edit_manager_fallback_chain(&up_id, &up, ChainEdit::Up(ix), cx))),
                    )
                    .child(
                        crate::work_outline::hints::details_button(("chat-item-manager-fallback-down", ix), "Down", theme)
                            .on_click(cx.listener(move |this, _, _, cx| this.edit_manager_fallback_chain(&down_id, &down, ChainEdit::Down(ix), cx))),
                    )
                    .child(
                        crate::work_outline::hints::details_button(("chat-item-manager-fallback-remove", ix), "Remove", theme)
                            .on_click(cx.listener(move |this, _, _, cx| this.edit_manager_fallback_chain(&remove_id, &remove, ChainEdit::Remove(ix), cx))),
                    ),
            );
        }
        let mut add_choices = div().flex().flex_wrap().gap(px(4.0));
        for (ix, (label, entry)) in fallback_add_choices(self.manager_models.models(&target, HarnessId::ClaudeCode)).into_iter().enumerate() {
            let (chain, add_id) = (chain.clone(), item_id.clone());
            let taken = chain.contains(&entry);
            let selector = format!("chat-item-manager-fallback-add:{label}");
            add_choices = add_choices.child(
                crate::components::outline_destination_choice(300 + ix, label, taken, theme)
                    .debug_selector(move || selector.clone())
                    .on_click(cx.listener(move |this, _, _, cx| {
                        this.edit_manager_fallback_chain(&add_id, &chain, ChainEdit::Toggle(entry.clone()), cx)
                    })),
            );
        }
        // The chain chips come from the Claude Code catalog; when it failed and
        // another harness is shown, the worker picker's note is not on screen.
        let claude_note = match self.manager_models.state(&target, HarnessId::ClaudeCode) {
            Some(CatalogState::Failed(error)) if viewed != HarnessId::ClaudeCode => Some(
                div()
                    .debug_selector(|| "chat-item-manager-fallback-models-error".into())
                    .child(muted(format!("Could not list Claude Code models for the chain: {}", short_error(error)))),
            ),
            _ => None,
        };
        let log = hand_off_log_lines(manager.role.as_ref(), |chat_id| {
            self.state.read(cx).chats.iter().find(|chat| chat.id == chat_id).and_then(|chat| chat.title.clone())
        });
        let mut block = div()
            .debug_selector(|| "chat-item-manager".into())
            .flex()
            .flex_col()
            .gap(px(4.0))
            .child(section_label(theme, section_icon("manager"), "Manager", "chat-item-manager-icon".into()))
            .child(
                div()
                    .debug_selector(move || format!("chat-item-manager-read-only:{}", if read_only { "On" } else { "Off" }))
                    .flex()
                    .items_center()
                    .gap(px(6.0))
                    .child(muted("Runs read-only".into()))
                    .child(
                        crate::work_outline::hints::details_button(
                            "chat-item-manager-read-only-toggle",
                            if read_only { "On" } else { "Off" },
                            theme,
                        )
                        .debug_selector(|| "chat-item-manager-read-only-toggle".into())
                        .on_click(cx.listener(move |this, _, _, cx| this.toggle_manager_read_only(&item_id, read_only, cx))),
                    ),
            )
            .child(muted("A change applies from the Manager's next run.".into()))
            .child(muted("Worker model".into()))
            .child(harnesses)
            .child(div().debug_selector(|| "chat-item-manager-worker-model".into()).child(choices))
            .children(catalog_note)
            .child(muted("Fallback chain".into()))
            .child(muted("On a credit or usage limit the project moves to the first entry after the Manager's own that it can use.".into()))
            .child(chain_rows)
            .child(add_choices)
            .children(claude_note)
            .child(muted("Hand-off log".into()));
        block = if log.is_empty() {
            block.child(muted("No hand-offs yet.".into()))
        } else {
            log.into_iter().fold(block, |block, line| {
                let selector = format!("chat-item-manager-log:{line}");
                block.child(div().debug_selector(move || selector.clone()).child(muted(line)))
            })
        };
        block.into_any_element()
    }

    /// Flip whether the project's Manager runs read-only. `drawn` is what the
    /// click saw; a click already pending wins, so two quick clicks toggle
    /// twice.
    pub(crate) fn toggle_manager_read_only(&mut self, item_id: &str, drawn: bool, cx: &mut Context<Self>) {
        let read_only = !self.manager_pending.pending_read_only(item_id).unwrap_or(drawn);
        if let Some((ticket, value)) = self.manager_pending.start_read_only(item_id, read_only) {
            self.send_manager_setting(item_id, ticket, value, cx);
        }
        cx.notify();
    }

    /// Load one harness's model catalog for the Manager settings unless it is
    /// loaded or loading (`retry` also reloads a failed one).
    fn ensure_manager_models(&mut self, target: &Option<String>, harness: HarnessId, retry: bool, cx: &mut Context<Self>) {
        if !self.manager_models.begin_load(target, harness, retry, std::time::Instant::now()) {
            return;
        }
        let task = self.state.read(cx).work_outline_actions().list_models(harness, target.clone(), retry);
        let target = target.clone();
        cx.spawn(async move |this, cx| {
            let result = task.await.map(|models| crate::pickers::normalize_model_rows(harness, models)).map_err(|error| error.message);
            this.update(cx, |this, cx| {
                this.manager_models.finish(&target, harness, result, std::time::Instant::now());
                cx.notify();
            })
            .ok();
        })
        .detach();
    }

    /// Show another harness's models in the project's worker model picker.
    pub(crate) fn show_manager_worker_harness(&mut self, item_id: &str, harness: HarnessId, cx: &mut Context<Self>) {
        self.manager_models.view(item_id, harness);
        cx.notify();
    }

    /// Reload a harness's catalog after a failed load.
    fn retry_manager_models(&mut self, target: &Option<String>, harness: HarnessId, cx: &mut Context<Self>) {
        self.ensure_manager_models(target, harness, true, cx);
        cx.notify();
    }

    /// Choose the model the project's Manager starts workers on; `None`
    /// restores the built-in default.
    pub(crate) fn set_manager_worker_model(&mut self, item_id: &str, worker_model: Option<mast_proto::StandingRoleModel>, cx: &mut Context<Self>) {
        if let Some((ticket, value)) = self.manager_pending.start_worker_model(item_id, worker_model) {
            self.send_manager_setting(item_id, ticket, value, cx);
        }
        cx.notify();
    }

    /// Apply one edit to the project's Manager fallback chain, written as the
    /// whole new chain. `chain` is what the click saw; an edit already pending
    /// is the base instead, so a second click builds on the first. An edit
    /// that changes nothing sends nothing.
    pub(crate) fn edit_manager_fallback_chain(
        &mut self, item_id: &str, chain: &[mast_proto::StandingRoleModel], edit: ChainEdit, cx: &mut Context<Self>,
    ) {
        let base = self.manager_pending.pending_fallback_chain(item_id).unwrap_or_else(|| chain.to_vec());
        let Some(fallback_chain) = edit_fallback_chain(&base, &edit) else { return };
        if let Some((ticket, value)) = self.manager_pending.start_fallback_chain(item_id, fallback_chain) {
            self.send_manager_setting(item_id, ticket, value, cx);
        }
        cx.notify();
    }

    /// Put one Manager setting edit on the wire, then settle it. An
    /// acknowledged value stays drawn until the watch frame carries it. A
    /// refused one rolls back and shows the error. A transport failure leaves
    /// it drawn, since the host may have applied it, and says so. A click that
    /// waited behind this one is sent next.
    fn send_manager_setting(
        &mut self, item_id: &str, ticket: crate::manager_pending::Ticket, value: crate::manager_pending::PendingValue,
        cx: &mut Context<Self>,
    ) {
        use crate::manager_pending::{Outcome, PendingValue};
        let mutation = match value {
            PendingValue::ReadOnly(read_only) => mast_proto::WorkOutlineMutation::SetManagerReadOnly(
                mast_proto::work_outline::SetManagerReadOnlyParams {
                    work_item_id: item_id.to_owned(),
                    read_only,
                    operation_id: crate::work_outline::actions::new_operation_id(),
                },
            ),
            PendingValue::WorkerModel(worker_model) => mast_proto::WorkOutlineMutation::SetManagerWorkerModel(
                mast_proto::work_outline::SetManagerWorkerModelParams {
                    work_item_id: item_id.to_owned(),
                    worker_model,
                    operation_id: crate::work_outline::actions::new_operation_id(),
                },
            ),
            PendingValue::FallbackChain(fallback_chain) => mast_proto::WorkOutlineMutation::SetManagerFallbackChain(
                mast_proto::work_outline::SetManagerFallbackChainParams {
                    work_item_id: item_id.to_owned(),
                    fallback_chain,
                    operation_id: crate::work_outline::actions::new_operation_id(),
                },
            ),
        };
        let task = self.state.read(cx).work_outline_actions().mutate(mutation);
        let item_id = item_id.to_owned();
        cx.spawn(async move |this, cx| {
            let result = task.await;
            let acked = result.is_ok() || result.as_ref().is_err_and(crate::work_outline::actions::is_transport_failure);
            this.update(cx, |this, cx| {
                if let Err(error) = result {
                    let message = if acked {
                        format!("{}. The change may not have saved.", error.message)
                    } else {
                        error.message
                    };
                    this.set_sidebar_error(message);
                }
                let outcome = if acked { Outcome::Acked(std::time::Instant::now()) } else { Outcome::Refused };
                if let Some((ticket, value)) = this.manager_pending.finish(&item_id, ticket, outcome) {
                    this.send_manager_setting(&item_id, ticket, value, cx);
                }
                cx.notify();
            })
            .ok();
            if acked {
                // Repaint once the grace and the hard cap have passed, so a
                // value no frame ever confirms stops being drawn. One task per
                // acknowledgement, not per render.
                let wait = crate::manager_pending::ACK_GRACE;
                cx.background_executor().timer(wait).await;
                this.update(cx, |_, cx| cx.notify()).ok();
                cx.background_executor().timer(crate::manager_pending::HARD_CAP.saturating_sub(wait)).await;
                this.update(cx, |_, cx| cx.notify()).ok();
            }
        })
        .detach();
    }

    /// Every open Needs you entry across the Spaces this device syncs, counted
    /// like the Mast Manager slot's amber count.
    fn mast_manager_needs_count(&self, cx: &App) -> usize {
        let state = self.state.read(cx);
        let spaces = all_space_snapshots(state);
        let chats = outline_chats(state);
        let native = crate::work_outline::required_actions_view::pending_native_inputs(
            state,
            &spaces,
            &chats,
            &RequestScope::Global,
        );
        crate::work_outline::required_actions::needs_you_count(&spaces, native.len())
    }

    /// The Mast Manager's Needs you card: the count, the scope note, a filter
    /// chip per Space with open entries, a banner per offline host device,
    /// then the list of every Space's entries (or the picked Space's).
    fn render_mast_manager_needs(&mut self, chat_id: &str, theme: &Theme, cx: &mut Context<Self>) -> AnyElement {
        use crate::work_outline::manager_needs::{self, HostDevice};
        let now = chrono::Utc::now();
        let (counts, banners) = {
            let state = self.state.read(cx);
            let spaces = all_space_snapshots(state);
            let chats = outline_chats(state);
            let native = crate::work_outline::required_actions_view::pending_native_inputs(
                state,
                &spaces,
                &chats,
                &RequestScope::Global,
            );
            let native_spaces: Vec<&str> = native.iter().map(|row| row.space_id()).collect();
            let counts = manager_needs::space_counts(&spaces, &native_spaces);
            let hosts = manager_needs::offline_hosts(
                &counts,
                |space| state.space_row(space).map(|space| space.device_id.clone()),
                |device| {
                    let row = state.devices.iter().find(|row| row.id == device)?;
                    (state.local_device_id.as_deref() != Some(device)).then(|| HostDevice {
                        name: row.name.clone(),
                        online: state.device_online(device, now),
                        last_seen: row.last_seen_at,
                    })
                },
            );
            let banners: Vec<(String, String)> = hosts
                .iter()
                .map(|host| (host.device_id.clone(), manager_needs::offline_banner(host, now)))
                .collect();
            (counts, banners)
        };
        let picked = self
            .mast_manager_needs_filter
            .as_ref()
            .filter(|(chat, _)| chat == chat_id)
            .map(|(_, space)| space.clone());
        let filter = manager_needs::effective_filter(picked.as_deref(), &counts).map(str::to_owned);
        let scope = manager_needs::needs_scope(true, None, filter.as_deref()).unwrap_or(RequestScope::Global);
        let list = self.mast_manager_needs_list(chat_id, scope, cx);
        let total: usize = counts.iter().map(|count| count.count).sum();
        let shown = filter
            .as_deref()
            .and_then(|space| counts.iter().find(|count| count.space_id == space))
            .map_or(total, |count| count.count);
        let note = manager_needs::scope_note(filter.as_deref(), &counts);

        let chip = |key: &str, label: String, count: usize, on: bool, space: Option<String>, cx: &mut Context<Self>| {
            let selector = format!("chat-item-needs-filter-{key}-{}", if on { "on" } else { "off" });
            let chat = chat_id.to_owned();
            div()
                .id(SharedString::from(format!("chat-item-needs-filter-{key}")))
                .debug_selector(move || selector.clone())
                .flex_none()
                .flex()
                .items_center()
                .gap(px(4.0))
                .h(px(20.0))
                .px(px(8.0))
                .rounded(px(10.0))
                .border_1()
                .border_color(theme.border)
                .text_size(crate::typography::ui_rems(11.0))
                .cursor_pointer()
                .map(|el| {
                    if on {
                        el.bg(theme.element_active).text_color(theme.text)
                    } else {
                        el.text_color(theme.text_muted).hover(|el| el.bg(theme.element_hover))
                    }
                })
                .child(SharedString::from(label))
                .child(
                    div()
                        .font_weight(gpui::FontWeight::SEMIBOLD)
                        .text_color(if on { theme.text } else { theme.text_faint })
                        .child(SharedString::from(count.to_string())),
                )
                .on_click(cx.listener(move |this, _, _, cx| {
                    this.mast_manager_needs_filter = space.clone().map(|space| (chat.clone(), space));
                    cx.notify();
                }))
        };
        let mut chips = div()
            .debug_selector(|| "chat-item-needs-filters".into())
            .flex()
            .flex_row()
            .flex_wrap()
            .gap(px(4.0));
        if counts.len() > 1 {
            chips = chips.child(chip("all", "All".into(), total, filter.is_none(), None, cx));
            for count in &counts {
                let on = filter.as_deref() == Some(count.space_id.as_str());
                chips = chips.child(chip(
                    &count.space_id,
                    count.label.clone(),
                    count.count,
                    on,
                    Some(count.space_id.clone()),
                    cx,
                ));
            }
        }
        let banners = banners.into_iter().map(|(device_id, text)| {
            div()
                .debug_selector(move || format!("chat-item-needs-offline-{device_id}"))
                .flex()
                .flex_row()
                .gap(px(6.0))
                .px(px(8.0))
                .py(px(5.0))
                .rounded(px(5.0))
                .border_1()
                .border_color(theme.warning.opacity(0.6))
                .text_size(crate::typography::ui_rems(11.0))
                .text_color(theme.text_muted)
                .child(div().flex_none().text_color(theme.warning).child("\u{26a0}"))
                .child(div().min_w_0().child(SharedString::from(text)))
        });
        crate::components::shell_parts::item_needs_card(theme, shown)
            .child(
                div()
                    .flex()
                    .items_center()
                    .gap(px(6.0))
                    .child(section_label(
                        theme,
                        section_icon("needs-you"),
                        "Needs you",
                        "chat-item-needs-you-icon".into(),
                    ))
                    .when(shown > 0, |el| el.child(crate::components::shell_parts::item_needs_count(theme, shown)))
                    .child(
                        div()
                            .debug_selector(|| "chat-item-needs-scope".into())
                            .ml_auto()
                            .min_w_0()
                            .truncate()
                            .text_size(crate::typography::ui_rems(11.0))
                            .text_color(theme.text_faint)
                            .child(SharedString::from(note)),
                    ),
            )
            .when(counts.len() > 1, |el| el.child(chips))
            .children(banners)
            .child(list)
            .into_any_element()
    }

    fn render_item_tab_sections(
        &mut self,
        facts: &ChatItemFacts,
        theme: &Theme,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let text = |value: String| crate::components::shell_parts::panel_text(theme, value, false);
        let muted = |value: String| crate::components::shell_parts::panel_text(theme, value, true);
        let link = |id: String, color: gpui::Hsla, underline: bool| crate::components::shell_parts::panel_link(theme, id, color, underline);
        let mut col = div().flex().flex_col().gap(px(10.0));
        if let Some((parent_id, parent_title, kind)) = self.reports_to(&facts.chat_id, cx) {
            col = col.child(
                div()
                    .debug_selector(|| "chat-item-reports-to".into())
                    .flex()
                    .flex_row()
                    .gap(px(4.0))
                    .child(muted("Reports to:".into()))
                    .child(
                        link("chat-item-reports-to-link".into(), theme.accent, false)
                            .child(format!("{parent_title} ({kind})"))
                            .on_click(cx.listener(move |this, _, _, cx| this.open_chat(parent_id.clone(), cx))),
                    ),
            );
        }
        let review_chat = self.branch_review_target(&facts.chat_id).map(|_| facts.chat_id.clone()).or_else(|| {
            let item = facts.item.as_ref()?;
            let state = self.state.read(cx);
            let load = state.work_outline(&item.space_id);
            let snapshot = load.snapshot()?;
            let item = snapshot.items.iter().find(|row| row.id == item.item_id)?;
            item.chat_ids.iter().find(|chat_id| self.branch_review_target(chat_id).is_some()).cloned()
        });
        if let Some(chat_id) = review_chat {
            let exists = self.branch_review_target(&chat_id).and_then(|target| self.existing_branch_review(&chat_id, target, cx)).is_some();
            col = col.child(link("chat-item-review-work".into(), theme.accent, false)
                .child(if exists { "Open review" } else { "Review this work" })
                .on_click(cx.listener(move |this, _, _, cx| this.open_branch_review_for_chat(chat_id.clone(), cx))));
        }

        // Path.
        if let Some(item) = &facts.item {
            col = col.child(
                div()
                    .debug_selector(|| "chat-item-path".into())
                    .flex()
                    .flex_col()
                    .gap(px(2.0))
                    .child(section_label(
                        theme,
                        section_icon("path"),
                        "Path",
                        "chat-item-path-icon".into(),
                    ))
                    .child(self.render_item_path(item, theme, cx)),
            );
        }

        // Admin: the grant badge (with Revoke) or the Grant link.
        if let Some(block) = self.render_item_tab_admin(&facts.chat_id, theme, cx) {
            col = col.child(
                div()
                    .flex()
                    .flex_col()
                    .gap(px(2.0))
                    .child(section_label(
                        theme,
                        crate::icons::SHIELD,
                        "Admin",
                        "chat-item-admin-icon".into(),
                    ))
                    .child(block),
            );
        }

        // Needs you: the grouped cards, inline actions, on top. The Mast
        // Manager lists every Space's, with or without an item of its own.
        if self.state.read(cx).is_mast_manager(&facts.chat_id) {
            col = col.child(self.render_mast_manager_needs(&facts.chat_id, theme, cx));
        } else if let Some(item) = &facts.item {
            let list = self.item_needs_list(&item.space_id, &item.item_id, cx);
            let open = list.read(cx).rows().open.len();
            col = col.child(
                crate::components::shell_parts::item_needs_card(theme, open)
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .gap(px(6.0))
                            .child(section_label(
                                theme,
                                section_icon("needs-you"),
                                "Needs you",
                                "chat-item-needs-you-icon".into(),
                            ))
                            .when(open > 0, |el| {
                                el.child(
                                    crate::components::shell_parts::item_needs_count(theme, open),
                                )
                            }),
                    )
                    .child(list),
            );
        }

        // Team roll-up and the first workers.
        let team = self.team_facts(&facts.chat_id, cx);
        if !team.is_empty() {
            col = col.child(self.render_item_tab_team(&team, theme, cx));
            col = col.child(self.render_item_tab_wake(&facts.chat_id, theme, cx));
        }

        // Running subagents.
        if let Some(block) = self.render_item_tab_subagents(&facts.chat_id, theme, cx) {
            col = col.child(block);
        }

        // Instructions.
        if let Some(item) = &facts.item {
            let space_id = item.space_id.clone();
            let item_id = item.item_id.clone();
            let summary = if item.instructions.inherited > 0 {
                format!(
                    "{} own \u{b7} +{} inherited",
                    item.instructions.own, item.instructions.inherited
                )
            } else {
                format!("{} own", item.instructions.own)
            };
            let drift = item.instructions.drift;
            let summary = if drift {
                format!("{summary} \u{b7} changed")
            } else {
                summary
            };
            let body = self.item_tab_open.contains("instructions").then(|| {
                let status = self.render_chat_instruction_status(&facts.chat_id, theme, cx);
                let proposals = self.render_chat_proposal_status(&facts.chat_id, theme, cx);
                div()
                    .flex()
                    .flex_col()
                    .gap(px(3.0))
                    .children(item.instructions.entries.iter().map(|entry| {
                        crate::components::shell_parts::instruction_entry(theme, entry)
                    }))
                    .child(
                        link("chat-item-instructions-edit".into(), theme.success, false)
                            .child("Edit")
                            .on_click(cx.listener(move |this, _, _, cx| {
                                this.open_work_item_in_overview(
                                    space_id.clone(),
                                    item_id.clone(),
                                    cx,
                                )
                            })),
                    )
                    .children(status)
                    .children(proposals)
                    .into_any_element()
            });
            col = col.child(self.item_accordion(
                "instructions",
                "Instructions",
                summary,
                drift,
                body,
                theme,
                cx,
            ));
        }

        // Runs in.
        let mut runs_summary = match (&facts.runs_in, &facts.branch) {
            (Some(path), Some(branch)) => format!("{path} \u{b7} \u{2387} {branch}"),
            (Some(path), None) => path.clone(),
            (None, Some(branch)) => format!("\u{2387} {branch}"),
            (None, None) => "Not started yet".to_owned(),
        };
        if let Some(root) = &facts.execution_root {
            runs_summary.push_str(&format!(" \u{b7} execution root: {root}"));
        }
        let body = self.item_tab_open.contains("runs-in").then(|| {
            let mut block = div().flex().flex_col().gap(px(2.0));
            if let Some(path) = &facts.runs_in {
                block = block.child(text(path.clone()));
            }
            if let Some(branch) = &facts.branch {
                block = block.child(muted(format!("\u{2387} {branch}")));
            }
            if let Some(root) = &facts.execution_root {
                let label = format!("Execution root: {root}");
                let selector = format!("chat-item-execution-root:{label}");
                block = block.child(
                    div()
                        .debug_selector(move || selector.clone())
                        .child(muted(label)),
                );
            }
            if facts.runs_in.is_none() && facts.branch.is_none() {
                block = block.child(muted("Not started yet".into()));
            }
            block.into_any_element()
        });
        col = col.child(self.item_accordion(
            "runs-in",
            "Runs in",
            runs_summary,
            false,
            body,
            theme,
            cx,
        ));

        // Model.
        let model_differs = facts.model.ran && facts.model.configured.is_some();
        let model_summary = format!(
            "{} \u{b7} {}",
            facts
                .model
                .label
                .clone()
                .unwrap_or_else(|| "default".into()),
            facts.model.detail()
        );
        let body = self.item_tab_open.contains("model").then(|| {
            muted(model_summary.clone())
                .when(model_differs, |el| el.text_color(theme.warning))
                .into_any_element()
        });
        col = col.child(self.item_accordion(
            "model",
            "Model",
            model_summary.clone(),
            model_differs,
            body,
            theme,
            cx,
        ));

        // Account.
        let account_summary = facts
            .account
            .clone()
            .unwrap_or_else(|| "Default login".into());
        let body = self
            .item_tab_open
            .contains("account")
            .then(|| match &facts.account {
                Some(account) => crate::components::shell_parts::item_account_badge(theme, account.clone()).into_any_element(),
                None => muted("Default login".into()).into_any_element(),
            });
        col = col.child(self.item_accordion(
            "account",
            "Account",
            account_summary,
            false,
            body,
            theme,
            cx,
        ));

        // Links.
        if facts.item.is_some() && (!facts.prs.is_empty() || facts.ticket.is_some()) {
            let mut parts: Vec<String> = facts
                .prs
                .iter()
                .map(|pr| {
                    if pr.number > 0 {
                        format!("PR #{}", pr.number)
                    } else {
                        "Pull request".to_owned()
                    }
                })
                .collect();
            if let Some(ticket) = &facts.ticket {
                parts.push(ticket.identifier.clone());
            }
            let body = self.item_tab_open.contains("links").then(|| {
                let mut block = div().flex().flex_col().gap(px(2.0));
                for (ix, pr) in facts.prs.iter().enumerate() {
                    let url = pr.url.clone();
                    block = block.child(
                        pr_link_row(format!("chat-item-pr-{ix}"), pr, theme).on_click(cx.listener(
                            move |this, _, window, cx| {
                                let external = window.modifiers().secondary();
                                this.open_web_reference(&url, external, window, cx)
                            },
                        )),
                    );
                }
                if let Some(ticket) = &facts.ticket {
                    let url = ticket.url.clone();
                    block = block.child(
                        ticket_link_row("chat-item-ticket".into(), ticket, theme).on_click(
                            cx.listener(move |this, _, window, cx| {
                                if let Some(url) = &url {
                                    let external = window.modifiers().secondary();
                                    this.open_web_reference(url, external, window, cx)
                                }
                            }),
                        ),
                    );
                }
                block.into_any_element()
            });
            col = col.child(self.item_accordion(
                "links",
                "Links",
                parts.join(" \u{b7} "),
                false,
                body,
                theme,
                cx,
            ));
        }

        // Plan.
        if let Some(plan) = facts.item.as_ref().and_then(|item| item.plan.as_ref()) {
            let id = plan.artifact_id.clone();
            let changed = crate::artifacts::questions_ui::list_marker(
                &plan.artifact_id,
                plan.revision,
                &crate::settings::current(cx).artifact_last_viewed,
            );
            let summary = format!("{} \u{b7} rev {}", plan.title, plan.revision);
            let body = self.item_tab_open.contains("plan").then(|| {
                link("chat-item-plan-open".into(), theme.text, true)
                    .flex()
                    .items_center()
                    .gap(px(6.0))
                    .child(SharedString::from(summary.clone()))
                    .children(changed.map(|(from, to)| {
                        crate::artifacts::questions_ui::changed_dot(
                            "chat-item-plan-changed".to_owned(),
                            from,
                            to,
                            theme,
                        )
                    }))
                    .on_click(cx.listener(move |this, _, window, cx| {
                        this.open_artifact(id.clone(), window, cx)
                    }))
                    .into_any_element()
            });
            col = col.child(self.item_accordion(
                "plan",
                "Plan",
                summary.clone(),
                false,
                body,
                theme,
                cx,
            ));
        }

        // Children.
        if let Some(item) = &facts.item
            && !item.children.is_empty()
        {
            let done = item.children.iter().filter(|child| child.done).count();
            let summary = format!("{} \u{b7} {done} done", item.children.len());
            let body = self.item_tab_open.contains("children").then(|| {
                let mut block = div().flex().flex_col().gap(px(2.0));
                for child in item.children.iter().take(CHILD_ROWS) {
                    let space_id = item.space_id.clone();
                    let child_id = child.id.clone();
                    let glyph = if child.done {
                        crate::icons::icon(crate::icons::CHECK)
                            .size(px(10.0))
                            .text_color(theme.success)
                            .into_any_element()
                    } else {
                        div()
                            .flex_none()
                            .size(px(8.0))
                            .rounded_full()
                            .border_1()
                            .border_color(theme.text_muted)
                            .into_any_element()
                    };
                    block = block.child(
                        link(format!("chat-item-child-{}", child.id), theme.text, true)
                            .flex()
                            .items_center()
                            .gap(px(6.0))
                            .child(div().w(px(10.0)).flex().justify_center().child(glyph))
                            .child(SharedString::from(
                                if child.title.trim().is_empty() {
                                    "Untitled"
                                } else {
                                    child.title.as_str()
                                }
                                .to_owned(),
                            ))
                            .on_click(cx.listener(move |this, _, _, cx| {
                                this.open_work_item_in_overview(
                                    space_id.clone(),
                                    child_id.clone(),
                                    cx,
                                )
                            })),
                    );
                }
                if item.children.len() > CHILD_ROWS {
                    block =
                        block.child(muted(format!("+{} more", item.children.len() - CHILD_ROWS)));
                }
                block.into_any_element()
            });
            col = col.child(
                self.item_accordion("children", "Children", summary, false, body, theme, cx),
            );
        }

        // No item: the way in.
        if facts.item.is_none() {
            let chat_id = facts.chat_id.clone();
            col = col.child(
                div()
                    .debug_selector(|| "chat-item-work-item".into())
                    .flex()
                    .flex_col()
                    .gap(px(2.0))
                    .child(section_label(
                        theme,
                        section_icon("work-item"),
                        "Work item",
                        "chat-item-work-item-icon".into(),
                    ))
                    .child(muted("No item. This chat is only in its Space.".into()))
                    .child(
                        link("chat-item-add-to-outline".into(), theme.success, false)
                            .child("Add to outline")
                            .on_click(cx.listener(move |this, _, window, cx| {
                                this.reveal_chat_in_outline(&chat_id, window, cx)
                            })),
                    ),
            );
        }

        let id_summary = format!("Chat {}", facts.chat_id.chars().take(8).collect::<String>());
        let body = self
            .item_tab_open
            .contains("identifiers")
            .then(|| self.render_identifiers(facts, theme, cx));
        col = col.child(self.item_accordion(
            "identifiers",
            "Identifiers",
            id_summary,
            false,
            body,
            theme,
            cx,
        ));
        col.into_any_element()
    }

    // ----------------------------------------------------------------------
    // Shared sections
    // ----------------------------------------------------------------------

    fn render_item_sections(
        &mut self,
        facts: &ChatItemFacts,
        surface: Surface,
        theme: &Theme,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let prefix = surface.prefix();
        let tab = surface == Surface::Tab;
        let section = |name: &'static str, label: &'static str| {
            let selector = format!("{prefix}-{name}");
            let icon_selector = format!("{prefix}-{name}-icon");
            let icon_path = section_icon(name);
            div()
                .debug_selector(move || selector.clone())
                .flex()
                .flex_col()
                .gap(px(2.0))
                .child(section_label(theme, icon_path, label, icon_selector))
        };
        let text = |value: String| crate::components::shell_parts::panel_text(theme, value, false);
        let muted = |value: String| crate::components::shell_parts::panel_text(theme, value, true);
        // Content links read as primary text with an underline; actions
        // (Edit, Answer, Add to outline) take the success tone.
        let link_with = |id: String, label: &'static str, color: gpui::Hsla, underline: bool| {
            crate::components::shell_parts::panel_link(theme, id, color, underline)
                .when(!label.is_empty(), |el| el.child(label))
        };
        let link = |id: String, label: &'static str| link_with(id, label, theme.text, true);
        let action_link =
            |id: String, label: &'static str| link_with(id, label, theme.success, false);
        let mut col = div().flex().flex_col().gap(px(12.0));

        // Path (the tab prints it in full; the card's header already shows it).
        if tab && let Some(item) = &facts.item {
            col = col.child(section("path", "Path").child(self.render_item_path(item, theme, cx)));
        }

        // Instructions.
        if let Some(item) = &facts.item {
            let space_id = item.space_id.clone();
            let item_id = item.item_id.clone();
            let summary = if item.instructions.inherited > 0 {
                format!(
                    "{} own \u{b7} +{} inherited",
                    item.instructions.own, item.instructions.inherited
                )
            } else {
                format!("{} own", item.instructions.own)
            };
            let status = self.render_chat_instruction_status(&facts.chat_id, theme, cx);
            let proposals = self.render_chat_proposal_status(&facts.chat_id, theme, cx);
            col = col.child(
                section("instructions", "Instructions")
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .gap(px(6.0))
                            .child(if item.instructions.drift {
                                muted(format!("{summary} \u{b7} changed")).text_color(theme.warning)
                            } else {
                                muted(format!("{summary} \u{b7} up to date"))
                            })
                            .child(
                                action_link(format!("{prefix}-instructions-edit"), "Edit")
                                    .on_click(cx.listener(move |this, _, _, cx| {
                                        this.open_work_item_in_overview(
                                            space_id.clone(),
                                            item_id.clone(),
                                            cx,
                                        )
                                    })),
                            ),
                    )
                    .children(status)
                    .children(proposals),
            );
        }

        // Runs in, model and account: the card leaves them to the header chips.
        if tab {
            let runs_in = {
                let mut block = section("runs-in", "Runs in");
                if let Some(path) = &facts.runs_in {
                    block = block.child(text(path.clone()));
                }
                if let Some(branch) = &facts.branch {
                    block = block.child(muted(format!("\u{2387} {branch}")));
                }
                if let Some(root) = &facts.execution_root {
                    block = block.child(muted(format!("Execution root: {root}")));
                }
                if facts.runs_in.is_none() && facts.branch.is_none() {
                    block = block.child(muted("Not started yet".into()));
                }
                block
            };
            col = col.child(runs_in);

            // Model and account.
            let model_differs = facts.model.ran && facts.model.configured.is_some();
            col = col.child(
                section("model", "Model").child(
                    div()
                        .flex()
                        .flex_wrap()
                        .items_baseline()
                        .gap(px(6.0))
                        .child(text(
                            facts
                                .model
                                .label
                                .clone()
                                .unwrap_or_else(|| "default".into()),
                        ))
                        .child(
                            muted(format!("\u{b7} {}", facts.model.detail()))
                                .when(model_differs, |el| el.text_color(theme.warning)),
                        ),
                ),
            );
            col = col.child(
                section("account", "Account").child(match &facts.account {
                    Some(account) => crate::components::shell_parts::item_account_badge(theme, account.clone()),
                    None => muted("Default login".into()),
                }),
            );
        }

        // Links.
        if let Some(item) = &facts.item
            && (!facts.prs.is_empty() || facts.ticket.is_some())
        {
            let _ = item;
            let mut block = section("links", "Links");
            for (ix, pr) in facts.prs.iter().enumerate() {
                let url = pr.url.clone();
                block = block.child(
                    pr_link_row(format!("{prefix}-pr-{ix}"), pr, theme).on_click(cx.listener(
                        move |this, _, window, cx| {
                            let external = window.modifiers().secondary();
                            this.open_web_reference(&url, external, window, cx)
                        },
                    )),
                );
            }
            if let Some(ticket) = &facts.ticket {
                let url = ticket.url.clone();
                block = block.child(
                    ticket_link_row(format!("{prefix}-ticket"), ticket, theme).on_click(
                        cx.listener(move |this, _, window, cx| {
                            if let Some(url) = &url {
                                let external = window.modifiers().secondary();
                                this.open_web_reference(url, external, window, cx)
                            }
                        }),
                    ),
                );
            }
            col = col.child(block);
        }

        // Needs you. The Mast Manager's card counts every Space's and links to
        // its Item tab, where they are listed.
        let mast_manager = self.state.read(cx).is_mast_manager(&facts.chat_id);
        if mast_manager && !tab {
            let count = self.mast_manager_needs_count(cx);
            if count > 0 {
                let label = format!("{count} need{} you across all Spaces", if count == 1 { "s" } else { "" });
                col = col.child(
                    section("needs-you", "Needs you").child(
                        div()
                            .flex()
                            .items_center()
                            .gap(px(6.0))
                            .child(div().flex_none().text_color(theme.warning).child("\u{26a0}"))
                            .child(div().flex_1().min_w_0().truncate().child(text(label)))
                            .child(
                                action_link(format!("{prefix}-needs-you-all"), "Open")
                                    .on_click(cx.listener(|this, _, _, cx| this.open_item_tab(cx))),
                            ),
                    ),
                );
            }
        } else if let Some(item) = &facts.item
            && !item.actions.is_empty()
        {
            let mut block = section("needs-you", "Needs you");
            for (ix, action) in item.actions.iter().enumerate() {
                let space_id = item.space_id.clone();
                let item_id = item.item_id.clone();
                block = block.child(
                    div()
                        .flex()
                        .items_center()
                        .gap(px(6.0))
                        .child(
                            div()
                                .flex_none()
                                .text_color(if action.plan_question {
                                    theme.accent
                                } else {
                                    theme.warning
                                })
                                .child(if action.plan_question {
                                    "\u{25cf}"
                                } else {
                                    "\u{26a0}"
                                }),
                        )
                        .child(
                            div()
                                .flex_1()
                                .min_w_0()
                                .truncate()
                                .child(text(action.text.clone())),
                        )
                        .child(
                            action_link(format!("{prefix}-answer-{ix}"), "Answer").on_click(
                                cx.listener(move |this, _, _, cx| {
                                    this.open_work_item_in_overview(
                                        space_id.clone(),
                                        item_id.clone(),
                                        cx,
                                    )
                                }),
                            ),
                        ),
                );
            }
            col = col.child(block);
        }

        // Plan.
        if let Some(plan) = facts.item.as_ref().and_then(|item| item.plan.as_ref()) {
            let id = plan.artifact_id.clone();
            let changed = crate::artifacts::questions_ui::list_marker(
                &plan.artifact_id,
                plan.revision,
                &crate::settings::current(cx).artifact_last_viewed,
            );
            col = col.child(
                section("plan", "Plan").child(
                    link(format!("{prefix}-plan-open"), "")
                        .flex()
                        .items_center()
                        .gap(px(6.0))
                        .child(SharedString::from(format!(
                            "{} \u{b7} rev {}",
                            plan.title, plan.revision
                        )))
                        .children(changed.map(|(from, to)| {
                            crate::artifacts::questions_ui::changed_dot(
                                format!("{prefix}-plan-changed"),
                                from,
                                to,
                                theme,
                            )
                        }))
                        .on_click(cx.listener(move |this, _, window, cx| {
                            this.open_artifact(id.clone(), window, cx)
                        })),
                ),
            );
        }

        // Children (the tab only).
        if tab
            && let Some(item) = &facts.item
            && !item.children.is_empty()
        {
            let mut block = section("children", "Children");
            for child in item.children.iter().take(CHILD_ROWS) {
                let space_id = item.space_id.clone();
                let child_id = child.id.clone();
                let glyph = if child.done {
                    crate::icons::icon(crate::icons::CHECK)
                        .size(px(10.0))
                        .text_color(theme.success)
                        .into_any_element()
                } else {
                    div()
                        .flex_none()
                        .size(px(8.0))
                        .rounded_full()
                        .border_1()
                        .border_color(theme.text_muted)
                        .into_any_element()
                };
                block = block.child(
                    link(format!("{prefix}-child-{}", child.id), "")
                        .flex()
                        .items_center()
                        .gap(px(6.0))
                        .child(div().w(px(10.0)).flex().justify_center().child(glyph))
                        .child(SharedString::from(
                            if child.title.trim().is_empty() {
                                "Untitled"
                            } else {
                                child.title.as_str()
                            }
                            .to_owned(),
                        ))
                        .on_click(cx.listener(move |this, _, _, cx| {
                            this.open_work_item_in_overview(space_id.clone(), child_id.clone(), cx)
                        })),
                );
            }
            if item.children.len() > CHILD_ROWS {
                block = block.child(muted(format!("+{} more", item.children.len() - CHILD_ROWS)));
            }
            col = col.child(block);
        }

        // No item: the way in.
        if facts.item.is_none() {
            let chat_id = facts.chat_id.clone();
            col = col.child(
                section("work-item", "Work item")
                    .child(muted("No item. This chat is only in its Space.".into()))
                    .child(
                        action_link(format!("{prefix}-add-to-outline"), "Add to outline").on_click(
                            cx.listener(move |this, _, window, cx| {
                                this.reveal_chat_in_outline(&chat_id, window, cx)
                            }),
                        ),
                    ),
            );
        }
        // Identifiers (the tab only): chat id, harness session id, workspace.
        if tab {
            col = col.child(self.render_identifiers(facts, theme, cx));
        }
        col.into_any_element()
    }

    /// Copy one identifier; its button flips to "Copied" for ~1.2s.
    pub(crate) fn copy_identifier(&mut self, key: &str, value: String, cx: &mut Context<Self>) {
        cx.write_to_clipboard(ClipboardItem::new_string(value));
        self.copied_chat_identity = Some(key.to_string());
        self.copied_chat_identity_clear = Some(cx.spawn(async move |this, cx| {
            cx.background_executor()
                .timer(Duration::from_millis(1200))
                .await;
            this.update(cx, |this, cx| {
                this.copied_chat_identity = None;
                this.copied_chat_identity_clear = None;
                cx.notify();
            })
            .ok();
        }));
        cx.notify();
    }

    fn render_identifiers(
        &mut self,
        facts: &ChatItemFacts,
        theme: &Theme,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let state = self.state.read(cx);
        let chat = state.chats.iter().find(|chat| chat.id == facts.chat_id);
        let session = chat
            .and_then(|chat| chat.harness_session_id.clone())
            .filter(|id| !id.trim().is_empty());
        let workspace = chat
            .and_then(|chat| chat.space_id.as_deref())
            .and_then(|id| state.space_row(id))
            .map(|space| space.path.clone());
        let rows = [
            ("chat", "Chat ID", Some(facts.chat_id.clone())),
            ("session", "Session ID", session),
            ("workspace", "Workspace", workspace),
        ];
        let mut block = div()
            .debug_selector(|| "chat-item-identifiers".into())
            .flex()
            .flex_col()
            .gap(px(3.0));
        for (key, label, value) in rows {
            let Some(value) = value else { continue };
            let copied = self.copied_chat_identity.as_deref() == Some(key);
            let id: SharedString = format!("chat-item-id-{key}").into();
            let copy_value = value.clone();
            block = block.child(
                crate::components::shell_parts::identifier_row(theme)
                    .child(
                        div()
                            .flex_none()
                            .w(px(72.0))
                            .text_color(theme.text_faint)
                            .child(label),
                    )
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .truncate()
                            .text_color(theme.text_muted)
                            .child(SharedString::from(value)),
                    )
                    .child(
                        crate::components::shell_parts::identifier_copy_button(theme, id, copied)
                            .on_click(cx.listener(move |this, _, _, cx| {
                                this.copy_identifier(key, copy_value.clone(), cx)
                            })),
                    ),
            );
        }
        block.into_any_element()
    }

    fn render_item_path(
        &mut self,
        item: &ItemSection,
        theme: &Theme,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let mut row = div().flex().flex_wrap().items_center().gap(px(4.0));
        for (ix, segment) in item.path.iter().enumerate() {
            let PathSegment { id, title } = segment;
            let space_id = item.space_id.clone();
            let item_id = id.clone();
            if ix > 0 {
                row = row.child(div().text_color(theme.text_faint).child("\u{203a}"));
            }
            row = row.child(
                crate::components::shell_parts::item_path_segment(theme, ix, if title.trim().is_empty() {
                        "Untitled".to_owned()
                    } else {
                        title.clone()
                    })
                    .on_click(cx.listener(move |this, _, window, cx| {
                        this.reveal_work_item_in_outline(&space_id, &item_id, window, cx)
                    })),
            );
        }
        row.into_any_element()
    }

    /// "Add to outline": show the chat in the Outline, where it can be moved
    /// under an item.
    fn reveal_chat_in_outline(
        &mut self,
        chat_id: &str,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.open_overview(cx);
        let page = self.ensure_overview_page(cx);
        page.update(cx, |overview, cx| {
            overview.focus_outline_on_chat(None, window, cx)
        });
        let key = crate::work_outline::model::row_key::chat(chat_id);
        let outline = page.read(cx).outline_entity();
        outline.update(cx, |outline, cx| outline.reveal(&key, cx));
    }

    /// Show `item_id` in the Outline (expanding collapsed ancestors).
    pub(super) fn reveal_work_item_in_outline(
        &mut self,
        space_id: &str,
        item_id: &str,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.open_overview(cx);
        let page = self.ensure_overview_page(cx);
        page.update(cx, |overview, cx| {
            overview.focus_outline_on_chat(None, window, cx)
        });
        let key = crate::work_outline::model::row_key::item(space_id, item_id);
        let outline = page.read(cx).outline_entity();
        outline.update(cx, |outline, cx| outline.reveal(&key, cx));
    }
}

/// One linked PR as a row: state icon, truncated title, `repo#n`, state,
/// checks dot and review decision. Without cached status it is just
/// "PR #N" (the fetch is under way). The caller adds the click handler.
/// Selectors: `<id>`, `<id>-title`, `<id>-state`, `<id>-checks`, `<id>-review`.
pub(super) fn pr_link_row(
    id: String,
    pr: &crate::chat_metadata::HeaderPr,
    theme: &Theme,
) -> gpui::Stateful<gpui::Div> {
    use crate::github::chip;
    let selector = |suffix: &str| {
        let selector = format!("{id}{suffix}");
        move || selector.clone()
    };
    let number = if pr.number > 0 {
        format!("#{}", pr.number)
    } else {
        String::new()
    };
    let repo_ref = match pr.repo() {
        Some(repo) => format!("{repo}{number}"),
        None => number.clone(),
    };
    let fallback = if pr.number > 0 {
        format!("PR #{}", pr.number)
    } else {
        "Pull request".to_owned()
    };
    let title = pr.title.as_deref().map(str::trim).filter(|t| !t.is_empty());
    let icon_color = pr.status.map_or(theme.text_faint, |status| {
        chip::state_color(status.state, theme)
    });
    let mut tip = vec![title.map_or_else(|| fallback.clone(), str::to_owned)];
    if !repo_ref.is_empty() && title.is_some() {
        tip.push(repo_ref.clone());
    }
    if let Some(status) = pr.status {
        tip.push(chip::state_label(status.state).to_owned());
        if let Some(label) = status.checks.and_then(chip::ci_label) {
            tip.push(label.to_owned());
        }
        if let Some(label) = chip::review_decision_label(status.review) {
            tip.push(label.to_owned());
        }
    }
    let tip: SharedString = tip.join("\n").into();
    let mut row = crate::components::shell_parts::panel_reference_row(theme, id.clone())
        .tooltip(move |_, cx| {
            cx.new(|_| crate::work_outline::chips::TextTooltip(tip.clone()))
                .into()
        })
        .child(
            crate::icons::icon(crate::icons::PULL_REQUEST)
                .flex_none()
                .size(px(11.0))
                .text_color(icon_color),
        )
        .child(
            div()
                .debug_selector(selector("-title"))
                .flex_1()
                .min_w_0()
                .truncate()
                .child(SharedString::from(title.map_or(fallback, str::to_owned))),
        );
    if title.is_some() && !repo_ref.is_empty() {
        row = row.child(
            crate::components::shell_parts::reference_label(theme, SharedString::from(repo_ref), theme.text_faint),
        );
    }
    if let Some(status) = pr.status {
        row = row.child(
            crate::components::shell_parts::reference_label(theme, chip::state_label(status.state).into(), chip::state_color(status.state, theme))
                .debug_selector(selector("-state")),
        );
        if let Some(ci) = status.checks.filter(|ci| chip::ci_glyph(*ci).is_some()) {
            row = row.child(
                crate::components::shell_parts::reference_status_dot(chip::ci_color(ci, theme))
                    .debug_selector(selector("-checks")),
            );
        }
        if let Some(label) = chip::review_decision_label(status.review) {
            row = row.child(
                crate::components::shell_parts::reference_label(theme, label.into(), theme.text_muted)
                    .debug_selector(selector("-review")),
            );
        }
    }
    row
}

/// A linked ticket row: tag icon, `ID title` truncated, Linear state.
pub(super) fn ticket_link_row(
    id: String,
    ticket: &crate::chat_metadata::HeaderTicket,
    theme: &Theme,
) -> gpui::Stateful<gpui::Div> {
    let tip: SharedString = match &ticket.title {
        Some(title) => format!("{} {title}", ticket.identifier),
        None => ticket.identifier.clone(),
    }
    .into();
    let text = tip.clone();
    crate::components::shell_parts::panel_reference_row(theme, id)
        .tooltip(move |_, cx| {
            cx.new(|_| crate::work_outline::chips::TextTooltip(tip.clone()))
                .into()
        })
        .child(
            crate::icons::icon(crate::icons::TAG)
                .flex_none()
                .size(px(11.0))
                .text_color(theme.text_muted),
        )
        .child(div().flex_1().min_w_0().truncate().child(text))
        .when_some(ticket.state.clone(), |el, state| {
            el.child(
                crate::components::shell_parts::reference_label(theme, SharedString::from(state), theme.text_muted),
            )
        })
}
