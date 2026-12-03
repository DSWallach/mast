//! The Space status briefing (Space Manager, option C): the Space Manager's
//! `space-status` artifact drawn as a morning briefing. A kicker with the
//! status date, a greeting that counts what needs the user, the summary,
//! numbered ask cards, then one row per project.
//!
//! [`briefing_view`] turns a [`SpaceStatus`] into display strings and is pure,
//! so the tests pin the copy. [`render_briefing`] draws it with the shared
//! components and theme tokens; the Space Manager colour is the role strip
//! of [`RoleColorKey::SpaceManager`].

use chrono::{Local, TimeZone, Timelike};
use gpui::{AnyElement, App, Div, Hsla, IntoElement, ParentElement, Rems, SharedString, Styled, div, prelude::*, px};
use mast_proto::{SpaceProjectStatus, SpaceStatus, SpaceStatusAsk, WorkOutlineSnapshot};
use mast_theme::RoleColorKey;

use crate::components::{ButtonSize, ButtonVariant, badge, button};
use crate::theme::Theme;

const DAY_MS: i64 = 24 * 60 * 60 * 1000;
/// Days the activity sparkline covers, oldest first.
pub(crate) const SPARK_DAYS: usize = 7;

/// One ask card.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct AskView {
    pub number: usize,
    pub title: String,
    pub detail: String,
    /// The first action is the primary button; the rest are secondary.
    pub actions: Vec<String>,
    /// The project's name when the ask names one.
    pub project: Option<String>,
    /// The project's item, for the chip's click.
    pub project_id: Option<String>,
    pub dedupe_key: String,
}

/// How a project row is edged, from its state and blockers.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum ProjectTone {
    Blocked,
    Waiting,
    Review,
    Building,
    Idle,
    Done,
}

impl ProjectTone {
    fn of(project: &SpaceProjectStatus) -> Self {
        let state = project.state.trim().to_ascii_lowercase();
        if !project.blockers.is_empty() || state.contains("blocked") {
            Self::Blocked
        } else if state.contains("wait") {
            Self::Waiting
        } else if state.contains("review") {
            Self::Review
        } else if state == "done" || state == "complete" || state == "completed" {
            Self::Done
        } else if project.stale_since_ms.is_some() || state.is_empty() || state.contains("idle") {
            Self::Idle
        } else {
            Self::Building
        }
    }

    fn edge(self, theme: &Theme) -> Hsla {
        match self {
            Self::Blocked => theme.danger,
            Self::Waiting => theme.role_strip(RoleColorKey::ProjectManager),
            Self::Review => theme.warning,
            Self::Building => theme.accent,
            Self::Idle => theme.border,
            Self::Done => theme.success,
        }
    }
}

/// One project row.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct ProjectRowView {
    pub item_id: String,
    pub name: String,
    pub tone: ProjectTone,
    pub state: String,
    pub coordination: String,
    /// "2 h ago: text", or `None` before the first digest.
    pub digest: Option<String>,
    pub blocker: Option<String>,
    pub role_chat: Option<String>,
    pub role_chat_id: Option<String>,
    pub open_actions: u32,
    /// "stale 3 d" once the project went quiet.
    pub stale: Option<String>,
    pub progress: String,
    /// Items touched per day, oldest first; empty without an outline.
    pub activity: Vec<u32>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct BriefingView {
    /// "Space status · Wednesday 2 December".
    pub kicker: String,
    /// "Good afternoon."
    pub greeting: String,
    /// "3 things need you." in the Space Manager colour; "Nothing needs you."
    /// with no asks.
    pub need_line: String,
    pub summary: String,
    /// "Updated 4 min ago".
    pub updated: String,
    pub asks: Vec<AskView>,
    pub projects: Vec<ProjectRowView>,
}

fn greeting(hour: u32) -> &'static str {
    match hour {
        5..=11 => "Good morning.",
        12..=17 => "Good afternoon.",
        _ => "Good evening.",
    }
}

/// "just now", "12 min ago", "3 h ago", "2 d ago".
pub(crate) fn ago(now_ms: i64, at_ms: i64) -> String {
    let minutes = (now_ms - at_ms).max(0) / 60_000;
    match minutes {
        0 => "just now".into(),
        1..=59 => format!("{minutes} min ago"),
        60..=1439 => format!("{} h ago", minutes / 60),
        _ => format!("{} d ago", minutes / 1440),
    }
}

fn coordination_label(wire: &str) -> String {
    match wire.trim() {
        "" | "off" => "No coordination".into(),
        other => {
            let mut chars = other.chars();
            chars
                .next()
                .map(|first| first.to_uppercase().chain(chars).collect())
                .unwrap_or_default()
        }
    }
}

/// An id → position index over one outline snapshot, with each item's
/// parent position, so ancestor walks cost one step per level instead of a
/// scan of the whole outline. Build it once per snapshot revision
/// ([`OutlineIndex::is_for`]) and reuse it across renders.
#[derive(Debug, Default)]
pub(crate) struct OutlineIndex {
    space_id: String,
    revision: u64,
    len: usize,
    position: std::collections::HashMap<String, usize>,
    parent: Vec<Option<usize>>,
}

impl OutlineIndex {
    pub(crate) fn new(snapshot: &WorkOutlineSnapshot) -> Self {
        let position: std::collections::HashMap<String, usize> = snapshot
            .items
            .iter()
            .enumerate()
            .map(|(index, item)| (item.id.clone(), index))
            .collect();
        let parent = snapshot
            .items
            .iter()
            .map(|item| item.parent_work_item_id.as_deref().and_then(|id| position.get(id).copied()))
            .collect();
        Self {
            space_id: snapshot.space_id.clone(),
            revision: snapshot.revision,
            len: snapshot.items.len(),
            position,
            parent,
        }
    }

    /// `id`'s item in `snapshot`, by the index when it is for `snapshot`.
    pub(crate) fn item<'a>(&self, snapshot: &'a WorkOutlineSnapshot, id: &str) -> Option<&'a mast_proto::WorkItemView> {
        if !self.is_for(snapshot) {
            return snapshot.item(id);
        }
        self.position.get(id).and_then(|index| snapshot.items.get(*index))
    }

    /// Whether this index was built from `snapshot`'s revision.
    pub(crate) fn is_for(&self, snapshot: &WorkOutlineSnapshot) -> bool {
        self.space_id == snapshot.space_id && self.revision == snapshot.revision && self.len == snapshot.items.len()
    }

    /// Items of each project's subtree (the project included) touched on
    /// each of the last [`SPARK_DAYS`] days, oldest first, for every id in
    /// `project_ids` in one pass over the outline. The second value counts
    /// ancestor steps, so a test can pin the cost to items × depth.
    pub(crate) fn activity(
        &self,
        snapshot: &WorkOutlineSnapshot,
        project_ids: &[&str],
        now_ms: i64,
    ) -> (std::collections::HashMap<String, Vec<u32>>, usize) {
        let mut days: std::collections::HashMap<String, Vec<u32>> = project_ids
            .iter()
            .map(|id| ((*id).to_owned(), vec![0; SPARK_DAYS]))
            .collect();
        let wanted: std::collections::HashMap<usize, &str> = project_ids
            .iter()
            .filter_map(|id| self.position.get(*id).map(|index| (*index, *id)))
            .collect();
        let mut steps = 0;
        if wanted.is_empty() || !self.is_for(snapshot) {
            return (days, steps);
        }
        for (index, item) in snapshot.items.iter().enumerate() {
            let age = (now_ms - item.updated_at).max(0) / DAY_MS;
            let Some(slot) = usize::try_from(age).ok().filter(|age| *age < SPARK_DAYS).map(|age| SPARK_DAYS - 1 - age)
            else {
                continue;
            };
            let mut cursor = Some(index);
            // The outline is shallow; the bound stops a malformed cycle.
            for _ in 0..64 {
                let Some(current) = cursor else { break };
                steps += 1;
                if let Some(project) = wanted.get(&current)
                    && let Some(counts) = days.get_mut(*project)
                {
                    counts[slot] += 1;
                }
                cursor = self.parent[current];
            }
        }
        (days, steps)
    }
}

/// Items of `project_id`'s subtree (the project included) touched on each of
/// the last [`SPARK_DAYS`] days, oldest first.
#[cfg(test)]
pub(crate) fn activity(snapshot: &WorkOutlineSnapshot, project_id: &str, now_ms: i64) -> Vec<u32> {
    let (mut days, _) = OutlineIndex::new(snapshot).activity(snapshot, &[project_id], now_ms);
    days.remove(project_id).unwrap_or_else(|| vec![0; SPARK_DAYS])
}

/// The briefing for `status` at `now_ms`. `chat_title` names a role chat;
/// `snapshot` (when loaded) supplies project names for asks and activity.
/// `index` is the snapshot's [`OutlineIndex`] when the caller keeps one;
/// without it (or when it is for another revision) one is built here.
pub(crate) fn briefing_view(
    status: &SpaceStatus,
    now_ms: i64,
    snapshot: Option<&WorkOutlineSnapshot>,
    index: Option<&OutlineIndex>,
    chat_title: &dyn Fn(&str) -> Option<String>,
) -> BriefingView {
    let local = Local.timestamp_millis_opt(status.updated_at_ms).single();
    let date = local
        .map(|at| at.format("%A %-d %B").to_string())
        .unwrap_or_default();
    let hour = Local
        .timestamp_millis_opt(now_ms)
        .single()
        .map(|at| at.hour())
        .unwrap_or(9);
    let built;
    let index = match (snapshot, index) {
        (Some(snapshot), Some(index)) if index.is_for(snapshot) => Some(index),
        (Some(snapshot), _) => {
            built = OutlineIndex::new(snapshot);
            Some(&built)
        }
        (None, _) => None,
    };
    let project_name = |id: &str| {
        status
            .projects
            .iter()
            .find(|project| project.item_id == id)
            .map(|project| project.name.clone())
            .filter(|name| !name.trim().is_empty())
            .or_else(|| {
                snapshot
                    .zip(index)
                    .and_then(|(snapshot, index)| index.item(snapshot, id))
                    .map(|item| item.title.clone())
            })
            .unwrap_or_else(|| "A project no longer in this Space".to_owned())
    };
    let asks = status
        .asks
        .iter()
        .enumerate()
        .map(|(index, ask): (usize, &SpaceStatusAsk)| AskView {
            number: index + 1,
            title: ask.title.clone(),
            detail: ask.detail.clone(),
            actions: ask
                .actions
                .iter()
                .filter(|action| !action.trim().is_empty())
                .cloned()
                .collect(),
            project: ask.project.as_deref().map(project_name),
            project_id: ask.project.clone(),
            dedupe_key: ask.dedupe_key.clone(),
        })
        .collect::<Vec<_>>();
    let need_line = match asks.len() {
        0 => "Nothing needs you.".to_owned(),
        1 => "1 thing needs you.".to_owned(),
        count => format!("{count} things need you."),
    };
    let project_ids = status.projects.iter().map(|project| project.item_id.as_str()).collect::<Vec<_>>();
    let mut activity = match (snapshot, index) {
        (Some(snapshot), Some(index)) => index.activity(snapshot, &project_ids, now_ms).0,
        _ => Default::default(),
    };
    let projects = status
        .projects
        .iter()
        .map(|project| ProjectRowView {
            item_id: project.item_id.clone(),
            name: if project.name.trim().is_empty() {
                project_name(&project.item_id)
            } else {
                project.name.clone()
            },
            tone: ProjectTone::of(project),
            state: if project.state.trim().is_empty() {
                "No state".into()
            } else {
                project.state.clone()
            },
            coordination: coordination_label(&project.coordination),
            digest: project
                .last_digest
                .as_ref()
                .filter(|digest| !digest.text.trim().is_empty())
                .map(|digest| format!("{}: {}", ago(now_ms, digest.at_ms), digest.text.trim())),
            blocker: project.blockers.first().cloned(),
            role_chat: project
                .role_chat
                .as_deref()
                .map(|chat| chat_title(chat).unwrap_or_else(|| "Role chat".into())),
            role_chat_id: project.role_chat.clone(),
            open_actions: project.open_actions,
            stale: project
                .stale_since_ms
                .map(|since| format!("stale {}", ago(now_ms, since).trim_end_matches(" ago"))),
            progress: format!("{} of {} items done", project.done, project.total),
            activity: activity.remove(&project.item_id).unwrap_or_default(),
        })
        .collect();
    BriefingView {
        kicker: if date.is_empty() {
            "Space status".into()
        } else {
            format!("Space status \u{b7} {date}")
        },
        greeting: greeting(hour).into(),
        need_line,
        summary: status.summary.trim().to_owned(),
        updated: format!("Updated {}", ago(now_ms, status.updated_at_ms)),
        asks,
        projects,
    }
}

// ── Rendering ────────────────────────────────────────────────────────────

/// The user message an ask's button sends the Space Manager holder chat.
pub(crate) fn ask_message(action: &str, title: &str, dedupe_key: &str) -> String {
    format!("{} \u{b7} {} [{}]", action.trim(), title.trim(), dedupe_key.trim())
}

/// What a click on the briefing asks its host to do.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum BriefingAction {
    /// An ask's button: the message for the Space Manager holder chat
    /// ([`ask_message`]).
    Ask { message: String },
    /// An ask's project chip.
    OpenProject(String),
    /// A project's role chat pill.
    OpenChat(String),
    /// Retry a failed load.
    Retry,
}

type OnAction = std::rc::Rc<dyn Fn(BriefingAction, &mut gpui::Window, &mut App)>;

fn type_size(theme: &Theme, pick: fn(&crate::ui_style::TypeRoles) -> Option<f32>, fallback: f32) -> Rems {
    crate::typography::ui_rems(pick(&theme.ui_style.type_roles()).unwrap_or(fallback))
}

fn panel_radius(theme: &Theme) -> gpui::Pixels {
    px(theme.ui_style.tokens.panel_radius.unwrap_or(12.0))
}

/// The page column: centred, 860 wide at most.
fn column(_theme: &Theme) -> Div {
    div().w_full().max_w(px(860.0)).mx_auto().px(px(24.0)).py(px(28.0)).flex().flex_col().gap(px(12.0))
}

fn card(theme: &Theme) -> Div {
    div()
        .rounded(panel_radius(theme))
        .border_1()
        .border_color(theme.border)
        .bg(theme.surface_raised)
}

fn kicker(text: String, theme: &Theme) -> Div {
    div()
        .text_size(type_size(theme, |roles| roles.label, 12.0))
        .font_weight(gpui::FontWeight::BOLD)
        .text_color(theme.role_strip(RoleColorKey::SpaceManager))
        .child(text.to_uppercase())
}

fn ask_card(ask: &AskView, can_ask: bool, theme: &Theme, on_action: &OnAction) -> AnyElement {
    let colour = theme.role_strip(RoleColorKey::SpaceManager);
    let number = div()
        .flex_none()
        .size(px(34.0))
        .rounded_full()
        .bg(colour)
        .text_color(theme.identity_foreground(colour))
        .flex()
        .items_center()
        .justify_center()
        .font_weight(gpui::FontWeight::EXTRA_BOLD)
        .child(ask.number.to_string());
    let buttons = ask.actions.iter().enumerate().map(|(index, label)| {
        let variant = if index == 0 { ButtonVariant::Primary } else { ButtonVariant::Secondary };
        let id = SharedString::from(format!("space-briefing-ask-{}-{index}", ask.number));
        let action = BriefingAction::Ask { message: ask_message(label, &ask.title, &ask.dedupe_key) };
        let on_action = on_action.clone();
        let selector = format!("space-briefing-ask-{}-action-{index}", ask.number);
        let button = crate::components::button_disabled(id, label.clone(), variant, ButtonSize::Md, theme, !can_ask)
            .debug_selector(move || selector.clone());
        if can_ask {
            button.on_click(move |_, window, cx| on_action(action.clone(), window, cx))
        } else {
            button.tooltip(|_, cx| {
                cx.new(|_| crate::work_outline::chips::TextTooltip("Start the Space Manager to answer here".into())).into()
            })
        }
    });
    let selector = format!("space-briefing-ask-{}", ask.number);
    card(theme)
        .debug_selector(move || selector.clone())
        .flex()
        .gap(px(16.0))
        .px(px(20.0))
        .py(px(18.0))
        .child(number)
        .child(
            div()
                .flex_1()
                .min_w_0()
                .flex()
                .flex_col()
                .gap(px(4.0))
                .child(
                    div()
                        .text_size(type_size(theme, |roles| roles.title, 16.0))
                        .font_weight(gpui::FontWeight::BOLD)
                        .text_color(theme.text)
                        .child(ask.title.clone()),
                )
                .when(!ask.detail.trim().is_empty(), |el| {
                    el.child(div().text_color(theme.text_muted).child(ask.detail.clone()))
                })
                .child(
                    div()
                        .mt(px(8.0))
                        .flex()
                        .flex_wrap()
                        .items_center()
                        .gap(px(8.0))
                        .children(buttons)
                        .child(div().flex_1())
                        .children(ask.project.clone().zip(ask.project_id.clone()).map(|(project, item)| {
                            let on_action = on_action.clone();
                            let selector = format!("space-briefing-ask-{}-project", ask.number);
                            div()
                                .id(SharedString::from(selector.clone()))
                                .debug_selector(move || selector.clone())
                                .cursor_pointer()
                                .child(badge(theme, project))
                                .on_click(move |_, window, cx| on_action(BriefingAction::OpenProject(item.clone()), window, cx))
                        })),
                ),
        )
        .into_any_element()
}

/// The activity sparkline of project row `number` (1-based, like the asks):
/// `space-briefing-sparkline-<number>`.
fn sparkline(number: usize, days: &[u32], quiet: bool, theme: &Theme) -> Div {
    let peak = days.iter().copied().max().unwrap_or(0).max(1) as f32;
    let colour = if quiet { theme.text_muted } else { theme.role_strip(RoleColorKey::SpaceManager) };
    let selector = format!("space-briefing-sparkline-{number}");
    div()
        .debug_selector(move || selector.clone())
        .h(px(34.0))
        .flex()
        .items_end()
        .gap(px(3.0))
        .children(days.iter().map(|&count| {
            let height = 3.0 + 31.0 * count as f32 / peak;
            div().w(px(8.0)).h(px(height)).rounded_sm().bg(colour.opacity(if count == 0 { 0.3 } else { 1.0 }))
        }))
}

fn project_row(number: usize, project: &ProjectRowView, theme: &Theme, on_action: &OnAction) -> AnyElement {
    let edge = project.tone.edge(theme);
    let blocker = project.blocker.clone().map(|text| {
        div()
            .flex()
            .gap(px(6.0))
            .text_color(theme.danger)
            .child(crate::icons::icon(crate::icons::DANGER_TRIANGLE).size(px(14.0)).text_color(theme.danger))
            .child(text)
    });
    let pill = project.role_chat.clone().map(|title| {
        let chat = project.role_chat_id.clone().unwrap_or_default();
        let on_action = on_action.clone();
        let selector = format!("space-briefing-role-chat-{}", project.item_id);
        let id = SharedString::from(selector.clone());
        crate::components::session_link_chip(
            div()
                .id(id)
                .debug_selector(move || selector.clone())
                .cursor_pointer()
                .child(title),
            theme,
        )
        .on_click(move |_, window, cx| on_action(BriefingAction::OpenChat(chat.clone()), window, cx))
    });
    let chips = div()
        .flex()
        .flex_wrap()
        .items_center()
        .gap(px(10.0))
        .children(pill)
        .when(project.open_actions > 0, |el| {
            el.child(badge(theme, format!("{} open", project.open_actions)))
        })
        .children(project.stale.clone().map(|stale| badge(theme, stale)));
    let selector = format!("space-briefing-project-{}", project.item_id);
    card(theme)
        .debug_selector(move || selector.clone())
        .w_full()
        // The project's state colours only the leading edge; the card keeps
        // its own border.
        .relative()
        .children(crate::components::role_accent_strip(edge, theme))
        .flex()
        // Narrow panels wrap the digest below the name rather than squeezing it to nothing.
        .flex_wrap()
        .items_center()
        .gap(px(20.0))
        .px(px(18.0))
        .py(px(16.0))
        .child(
            div()
                .w(px(230.0))
                .flex_none()
                .flex()
                .flex_col()
                .gap(px(6.0))
                .child(
                    div()
                        .text_size(type_size(theme, |roles| roles.title, 16.0))
                        .font_weight(gpui::FontWeight::BOLD)
                        .text_color(theme.text)
                        .child(project.name.clone()),
                )
                .child(
                    div()
                        .flex()
                        .flex_wrap()
                        .gap(px(6.0))
                        .child(badge(theme, project.state.clone()))
                        .child(badge(theme, project.coordination.clone())),
                ),
        )
        .child(
            div()
                .flex_1()
                .min_w(px(240.0))
                .flex()
                .flex_col()
                .gap(px(7.0))
                .text_size(type_size(theme, |roles| roles.secondary, 13.0))
                .child(
                    div()
                        .text_color(theme.text_muted)
                        .child(project.digest.clone().unwrap_or_else(|| "No digest yet".into())),
                )
                .children(blocker)
                .child(chips),
        )
        .child(
            div()
                .w(px(190.0))
                .flex_none()
                .flex()
                .flex_col()
                .items_end()
                .gap(px(6.0))
                .text_size(type_size(theme, |roles| roles.secondary, 13.0))
                .text_color(theme.text_muted)
                .when(!project.activity.is_empty(), |el| {
                    el.child(sparkline(number, &project.activity, project.stale.is_some(), theme))
                })
                .child(project.progress.clone()),
        )
        .into_any_element()
}

/// The briefing page.
/// `can_ask`: the Space Manager has a holder chat; without one the ask
/// buttons are disabled with a tooltip.
pub(crate) fn render_briefing(view: &BriefingView, can_ask: bool, theme: &Theme, on_action: OnAction) -> AnyElement {
    let colour = theme.role_strip(RoleColorKey::SpaceManager);
    let headline = div()
        .id("space-briefing-headline")
        .role(gpui::Role::Group)
        .aria_label(format!("{} {}", view.greeting, view.need_line))
        .debug_selector(|| "space-briefing-headline".into())
        .text_size(type_size(theme, |roles| roles.display, 28.0))
        .font_weight(gpui::FontWeight::BOLD)
        .text_color(theme.text)
        .flex()
        .flex_wrap()
        .gap_x(px(8.0))
        .child(view.greeting.clone())
        .child(div().text_color(colour).child(view.need_line.clone()));
    let mut page = column(theme)
        .child(kicker(view.kicker.clone(), theme))
        .child(headline)
        .when(!view.summary.is_empty(), |el| {
            el.child(
                div()
                    .debug_selector(|| "space-briefing-summary".into())
                    .text_size(type_size(theme, |roles| roles.title, 16.0))
                    .text_color(theme.text_muted)
                    .child(view.summary.clone()),
            )
        })
        .child(
            div()
                .text_size(type_size(theme, |roles| roles.secondary, 12.0))
                .text_color(theme.text_muted)
                .child(view.updated.clone()),
        );
    page = page.children(view.asks.iter().map(|ask| ask_card(ask, can_ask, theme, &on_action)));
    if !view.projects.is_empty() {
        page = page
            .child(
                div()
                    .mt(px(14.0))
                    .text_size(type_size(theme, |roles| roles.title, 16.0))
                    .font_weight(gpui::FontWeight::BOLD)
                    .text_color(theme.text)
                    .child(format!("Every project \u{b7} {}", view.projects.len())),
            )
            .children(view.projects.iter().enumerate().map(|(index, project)| project_row(index + 1, project, theme, &on_action)));
    }
    scroller(theme, page)
}

fn scroller(theme: &Theme, page: Div) -> AnyElement {
    div()
        .id("space-briefing")
        .debug_selector(|| "space-briefing".into())
        .size_full()
        .overflow_y_scroll()
        .bg(theme.bg)
        .child(page)
        .into_any_element()
}

/// Which empty or error card to show in place of the briefing.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum BriefingNotice {
    /// The Space Manager is off.
    Off,
    /// On, but no Space status has been published yet.
    NotYet,
    /// The status could not be read; the validator's or loader's message.
    Error(String),
}

pub(crate) fn render_notice(notice: &BriefingNotice, theme: &Theme, on_action: OnAction) -> AnyElement {
    let (selector, title, body, retry) = match notice {
        BriefingNotice::Off => (
            "space-briefing-off",
            "The Space Manager is off".to_owned(),
            "Turn it on in Space settings \u{2192} Roles: select the Space at the top of the outline. It reads every project, sends a briefing like this one each morning and asks you only what needs you.".to_owned(),
            false,
        ),
        BriefingNotice::NotYet => (
            "space-briefing-empty",
            "No Space status yet".to_owned(),
            "The Space Manager publishes one after its first read of the Space.".to_owned(),
            false,
        ),
        BriefingNotice::Error(message) => (
            "space-briefing-error",
            "The Space status couldn\u{2019}t be read".to_owned(),
            message.clone(),
            true,
        ),
    };
    let tone = if retry { theme.danger } else { theme.role_strip(RoleColorKey::SpaceManager) };
    let card = card(theme)
        .debug_selector(move || selector.into())
        .border_color(tone.opacity(0.6))
        .flex()
        .flex_col()
        .gap(px(8.0))
        .p(px(20.0))
        .child(
            div()
                .text_size(type_size(theme, |roles| roles.title, 16.0))
                .font_weight(gpui::FontWeight::BOLD)
                .text_color(theme.text)
                .child(title),
        )
        .child(div().text_color(theme.text_muted).child(body))
        .when(retry, |el| {
            el.child(
                div().child(
                    button("space-briefing-retry", "Retry", ButtonVariant::Secondary, ButtonSize::Md, theme)
                        .debug_selector(|| "space-briefing-retry".into())
                        .on_click(move |_, window, cx| on_action(BriefingAction::Retry, window, cx)),
                ),
            )
        });
    scroller(theme, column(theme).child(kicker("Space status".into(), theme)).child(card))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::work_outline::store::fixture_item;
    use mast_proto::{SpaceDigestRef, WorkItemStatus, WorkItemView};

    const NOW: i64 = 1_765_000_000_000;

    fn status() -> SpaceStatus {
        SpaceStatus {
            updated_at_ms: NOW - 4 * 60_000,
            summary: "Two of three projects are moving.".into(),
            asks: vec![
                SpaceStatusAsk {
                    topic: "release".into(),
                    title: "Approve the 0.3.2 release".into(),
                    detail: "All items landed and reviewed.".into(),
                    project: Some("p1".into()),
                    actions: vec!["Approve".into(), "Hold".into(), " ".into()],
                    dedupe_key: "release-0.3.2".into(),
                },
                SpaceStatusAsk {
                    title: "Pick a build slot policy".into(),
                    actions: vec!["Open".into()],
                    dedupe_key: "slots".into(),
                    ..Default::default()
                },
            ],
            projects: vec![
                SpaceProjectStatus {
                    item_id: "p1".into(),
                    name: "Mast".into(),
                    coordination: "manager".into(),
                    role_chat: Some("c1".into()),
                    state: "active".into(),
                    last_digest: Some(SpaceDigestRef { at_ms: NOW - 2 * 3_600_000, text: "T11 in review".into() }),
                    blockers: vec![],
                    open_actions: 2,
                    stale_since_ms: None,
                    done: 3,
                    total: 8,
                },
                SpaceProjectStatus {
                    item_id: "p2".into(),
                    name: String::new(),
                    coordination: "off".into(),
                    state: "active".into(),
                    blockers: vec!["Waiting on a desktop slot".into()],
                    stale_since_ms: Some(NOW - 3 * DAY_MS),
                    ..Default::default()
                },
            ],
        }
    }

    fn snapshot() -> WorkOutlineSnapshot {
        let item = |id: &str, parent: Option<&str>, title: &str, updated_at: i64| WorkItemView {
            updated_at,
            ..fixture_item(id, "space", parent, id, title, WorkItemStatus::Active, &[], &[])
        };
        WorkOutlineSnapshot {
            items: vec![
                item("p1", None, "Mast", NOW - 10 * DAY_MS),
                item("a", Some("p1"), "A", NOW - 60_000),
                item("b", Some("a"), "B", NOW - DAY_MS - 1),
                item("p2", None, "Docs site", NOW - 2 * DAY_MS - 1),
            ],
            ..Default::default()
        }
    }

    #[test]
    fn space_manager_briefing_renders_summary_and_numbered_asks() {
        let snapshot = snapshot();
        let title = |id: &str| (id == "c1").then(|| "Mast Manager chat".to_owned());
        let view = briefing_view(&status(), NOW, Some(&snapshot), None, &title);
        assert!(view.kicker.starts_with("Space status \u{b7} "), "{}", view.kicker);
        assert_eq!(view.need_line, "2 things need you.");
        assert_eq!(view.summary, "Two of three projects are moving.");
        assert_eq!(view.updated, "Updated 4 min ago");
        assert_eq!(view.asks.iter().map(|ask| ask.number).collect::<Vec<_>>(), [1, 2]);
        assert_eq!(view.asks[0].actions, ["Approve", "Hold"], "blank actions are dropped");
        assert_eq!(view.asks[0].project.as_deref(), Some("Mast"));
        assert_eq!(view.asks[1].project, None);

        let mast = &view.projects[0];
        assert_eq!(mast.tone, ProjectTone::Building);
        assert_eq!(mast.coordination, "Manager");
        assert_eq!(mast.digest.as_deref(), Some("2 h ago: T11 in review"));
        assert_eq!(mast.role_chat.as_deref(), Some("Mast Manager chat"));
        assert_eq!(mast.progress, "3 of 8 items done");
        assert_eq!(mast.activity, [0, 0, 0, 0, 0, 1, 1], "subtree items by day, oldest first");

        let docs = &view.projects[1];
        assert_eq!(docs.name, "Docs site", "a nameless project takes its item's title");
        assert_eq!(docs.tone, ProjectTone::Blocked);
        assert_eq!(docs.coordination, "No coordination");
        assert_eq!(docs.blocker.as_deref(), Some("Waiting on a desktop slot"));
        assert_eq!(docs.stale.as_deref(), Some("stale 3 d"));
        assert_eq!(docs.digest, None);
        assert_eq!(docs.role_chat, None);
    }

    /// F1: ten projects of 2,000 items each. Activity for every project is
    /// one pass over the outline with ancestor walks through the index, so
    /// the work is bounded by items × depth, not items² × projects.
    #[test]
    fn briefing_activity_stays_linear_over_a_large_outline() {
        const PROJECTS: usize = 10;
        const PER_PROJECT: usize = 2_000;
        let mut items = Vec::with_capacity(PROJECTS * (PER_PROJECT + 1));
        for project in 0..PROJECTS {
            let project_id = format!("p{project}");
            items.push(WorkItemView {
                updated_at: NOW - 10 * DAY_MS,
                ..fixture_item(&project_id, "space", None, &project_id, "Project", WorkItemStatus::Active, &[], &[])
            });
            for child in 0..PER_PROJECT {
                // Four levels: every 10th item hangs under the one before it.
                let parent = if child % 10 == 0 || child % 4 == 0 {
                    project_id.clone()
                } else {
                    format!("{project_id}-{}", child - 1)
                };
                let id = format!("{project_id}-{child}");
                items.push(WorkItemView {
                    updated_at: NOW - (child % SPARK_DAYS) as i64 * DAY_MS - 1,
                    ..fixture_item(&id, "space", Some(&parent), &id, "Item", WorkItemStatus::Active, &[], &[])
                });
            }
        }
        let snapshot = WorkOutlineSnapshot { space_id: "space".into(), revision: 7, items, ..Default::default() };
        let total = snapshot.items.len();
        let index = OutlineIndex::new(&snapshot);
        assert!(index.is_for(&snapshot));
        let ids = (0..PROJECTS).map(|project| format!("p{project}")).collect::<Vec<_>>();
        let id_refs = ids.iter().map(String::as_str).collect::<Vec<_>>();
        let (days, steps) = index.activity(&snapshot, &id_refs, NOW);
        assert!(steps <= total * 5, "{steps} ancestor steps for {total} items: not linear");
        for id in &ids {
            assert_eq!(days[id].iter().sum::<u32>() as usize, PER_PROJECT, "{id}: every child counted once");
        }

        let status = SpaceStatus {
            updated_at_ms: NOW,
            projects: ids
                .iter()
                .map(|id| SpaceProjectStatus { item_id: id.clone(), ..Default::default() })
                .collect(),
            ..Default::default()
        };
        let view = briefing_view(&status, NOW, Some(&snapshot), Some(&index), &|_| None);
        assert_eq!(view.projects.len(), PROJECTS);
        assert!(view.projects.iter().all(|row| row.activity.iter().sum::<u32>() as usize == PER_PROJECT));
        assert_eq!(view.projects[3].name, "Project", "a nameless project's title comes through the index");

        let moved = WorkOutlineSnapshot { revision: 8, ..snapshot.clone() };
        assert!(!index.is_for(&moved), "a new revision needs a new index");
        let rebuilt = briefing_view(&status, NOW, Some(&moved), Some(&index), &|_| None);
        assert_eq!(rebuilt.projects, view.projects, "a stale index is rebuilt, not trusted");
    }

    #[test]
    fn an_ask_button_sends_action_title_and_key() {
        let view = briefing_view(&status(), NOW, None, None, &|_| None);
        let ask = &view.asks[0];
        assert_eq!(ask.project_id.as_deref(), Some("p1"));
        assert_eq!(
            ask_message(&ask.actions[0], &ask.title, &ask.dedupe_key),
            "Approve \u{b7} Approve the 0.3.2 release [release-0.3.2]"
        );
        assert_eq!(view.projects[0].role_chat_id.as_deref(), Some("c1"));
    }

    #[test]
    fn an_unknown_project_reads_as_a_sentence_not_its_id() {
        let mut status = status();
        status.asks[0].project = Some("p-gone".into());
        let view = briefing_view(&status, NOW, None, None, &|_| None);
        assert_eq!(view.asks[0].project.as_deref(), Some("A project no longer in this Space"));
        assert_eq!(view.asks[0].project_id.as_deref(), Some("p-gone"));
    }

    #[test]
    fn the_headline_counts_one_and_none() {
        let mut one = status();
        one.asks.truncate(1);
        assert_eq!(briefing_view(&one, NOW, None, None, &|_| None).need_line, "1 thing needs you.");
        let none = SpaceStatus { updated_at_ms: NOW, ..Default::default() };
        let view = briefing_view(&none, NOW, None, None, &|_| None);
        assert_eq!(view.need_line, "Nothing needs you.");
        assert!(view.asks.is_empty() && view.projects.is_empty());
        assert_eq!(view.updated, "Updated just now");
    }

    #[test]
    fn project_tones_follow_state_blockers_and_staleness() {
        let project = |state: &str| SpaceProjectStatus { state: state.into(), ..Default::default() };
        assert_eq!(ProjectTone::of(&project("Waiting on the user")), ProjectTone::Waiting);
        assert_eq!(ProjectTone::of(&project("in review")), ProjectTone::Review);
        assert_eq!(ProjectTone::of(&project("done")), ProjectTone::Done);
        assert_eq!(ProjectTone::of(&project("")), ProjectTone::Idle);
        assert_eq!(ProjectTone::of(&project("blocked")), ProjectTone::Blocked);
        let quiet = SpaceProjectStatus { state: "active".into(), stale_since_ms: Some(1), ..Default::default() };
        assert_eq!(ProjectTone::of(&quiet), ProjectTone::Idle);
    }

    #[test]
    fn ages_read_in_minutes_hours_and_days() {
        assert_eq!(ago(NOW, NOW + 5_000), "just now", "a clock ahead reads as now");
        assert_eq!(ago(NOW, NOW - 59 * 60_000), "59 min ago");
        assert_eq!(ago(NOW, NOW - 23 * 3_600_000), "23 h ago");
        assert_eq!(ago(NOW, NOW - 2 * DAY_MS), "2 d ago");
    }
}
