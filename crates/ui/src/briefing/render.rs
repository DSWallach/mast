//! Draws the Briefing page from its [`view`](super::view) model with the
//! shared components and theme tokens. Rows carry a leading status badge and
//! no role stripe or tone edge (D-68).

use chrono::NaiveDate;
use gpui::{
    AnyElement, App, Context, Div, Hsla, IntoElement, KeyDownEvent, ParentElement, Render, Rems, SharedString, Styled,
    Window, canvas, div, point, prelude::*, px,
};

use super::view::{
    self, AskView, Badge, EditionView, LinkView, QuietView, RunEntry, RunLine, RunListView, SectionView, SpaceRowView,
    SpaceStatusView, Tone, ViewContext,
};
use super::{BriefingPage, BriefingPageEvent, BriefingTarget, links};
use crate::components::{ButtonSize, ButtonVariant, badge as chip, button};
use crate::theme::Theme;

fn type_size(theme: &Theme, pick: fn(&crate::ui_style::TypeRoles) -> Option<f32>, fallback: f32) -> Rems {
    crate::typography::ui_rems(pick(&theme.ui_style.type_roles()).unwrap_or(fallback))
}

fn panel_radius(theme: &Theme) -> gpui::Pixels {
    px(theme.ui_style.tokens.panel_radius.unwrap_or(12.0))
}

fn control_radius(theme: &Theme) -> gpui::Pixels {
    px(theme.ui_style.tokens.control_radius.unwrap_or(Theme::CONTROL_RADIUS))
}

/// The layout's presentation choices, read from its behaviour flags rather
/// than by naming layouts: dense (Compact), status words and help cards (Guided).
#[derive(Debug, Clone, Copy)]
struct Density {
    dense: bool,
    words: bool,
    help: bool,
}

impl Density {
    fn of(theme: &Theme) -> Self {
        let b = theme.ui_style.behavior;
        Self { dense: b.compact_overview_navigation, words: b.status_words, help: b.help_cards }
    }
}

/// The keyboard focus ring for a clickable row (the mockup's
/// `.sec-hd:focus-visible`): a 2 px accent ring drawn on a border that is
/// transparent until the row has keyboard focus.
fn focus_ring<E: Styled + InteractiveElement>(el: E, theme: &Theme) -> E {
    let accent = theme.accent;
    el.border_2().border_color(gpui::transparent_black()).focus_visible(move |s| s.border_color(accent))
}

fn card(theme: &Theme) -> Div {
    div().rounded(panel_radius(theme)).border_1().border_color(theme.border).bg(theme.surface_raised)
}

fn heading(text: impl Into<SharedString>, theme: &Theme) -> Div {
    div()
        .mt(px(14.0))
        .text_size(type_size(theme, |roles| roles.title, 16.0))
        .font_weight(gpui::FontWeight::BOLD)
        .text_color(theme.text)
        .child(text.into())
}

fn muted(text: impl Into<SharedString>, theme: &Theme) -> Div {
    div().text_size(type_size(theme, |roles| roles.secondary, 12.0)).text_color(theme.text_muted).child(text.into())
}

fn tone_colour(tone: Tone, theme: &Theme) -> Hsla {
    match tone {
        Tone::Ok => theme.success,
        Tone::Partial | Tone::Waiting => theme.warning,
        Tone::Failed => theme.danger,
        Tone::Muted => theme.text_faint,
    }
}

fn tone_icon(tone: Tone) -> &'static str {
    match tone {
        Tone::Ok => crate::icons::CHECK,
        Tone::Partial => crate::icons::INFO_CIRCLE,
        Tone::Failed => crate::icons::DANGER_TRIANGLE,
        Tone::Waiting => crate::icons::CLOCK_CIRCLE,
        Tone::Muted => crate::icons::STOP,
    }
}

/// The leading status badge: an icon on a washed square (§10).
fn status_badge(badge: Badge, theme: &Theme, layout: Density) -> Div {
    let colour = tone_colour(badge.tone, theme);
    let size = if layout.dense { 20.0 } else { 24.0 };
    div()
        .flex_none()
        .size(px(size))
        .rounded(control_radius(theme))
        .bg(colour.opacity(0.14))
        .flex()
        .items_center()
        .justify_center()
        .child(crate::icons::icon(tone_icon(badge.tone)).size(px(size * 0.6)).text_color(colour))
}

/// Diagonal hatching behind the gap row, clipped to its bounds.
fn hatching(colour: Hsla) -> impl IntoElement {
    canvas(
        |_, _, _| (),
        move |bounds, _, window, _| {
            window.with_content_mask(Some(gpui::ContentMask { bounds }), |window| {
                let (w, h) = (f32::from(bounds.size.width), f32::from(bounds.size.height));
                let mut offset = -h;
                while offset < w {
                    let mut path = gpui::PathBuilder::stroke(px(1.0));
                    path.move_to(point(bounds.origin.x + px(offset), bounds.origin.y + px(h)));
                    path.line_to(point(bounds.origin.x + px(offset + h), bounds.origin.y));
                    if let Ok(path) = path.build() {
                        window.paint_path(path, colour);
                    }
                    offset += 9.0;
                }
            });
        },
    )
    .absolute()
    .inset_0()
}

impl BriefingPage {
    pub(super) fn view_model(&self, cx: &App) -> Option<EditionView> {
        let reply = self.reply.as_ref()?;
        let state = self.state.read(cx);
        let user = state.auth_user().and_then(|u| u.name.clone());
        let first_name = user.as_deref().and_then(|n| n.split_whitespace().next()).map(str::to_owned);
        let space_name = match &self.target {
            BriefingTarget::Space(id) => state
                .spaces
                .iter()
                .find(|s| s.id == *id)
                .map(|s| s.name.clone().unwrap_or_else(|| s.path.rsplit('/').next().unwrap_or(&s.path).to_owned())),
            BriefingTarget::Global => None,
        };
        let device_name = |id: &str| state.device_name(id).map(str::to_owned);
        let (hour, _, _) = view::local_hour(chrono::Utc::now());
        let ctx = ViewContext {
            device_name: &device_name,
            first_name: first_name.as_deref(),
            hour: self.fixed_hour.unwrap_or(hour),
            space_name: space_name.as_deref(),
        };
        Some(view::edition_view(reply, &ctx))
    }

    fn render_header(&self, view: &EditionView, theme: &Theme, cx: &mut Context<Self>) -> AnyElement {
        let dates: Vec<(NaiveDate, mast_proto::briefing::DayTone)> =
            self.reply.as_ref().map(|r| r.dates.iter().map(|d| (d.date, d.tone)).collect()).unwrap_or_default();
        let current = self.reply.as_ref().map(|r| r.date);
        // ‹ goes to an older day, › to a newer one, even from a day with no edition.
        let days: Vec<NaiveDate> = dates.iter().map(|(d, _)| *d).collect();
        let (older, newer) = view::neighbour_days(&days, current);
        let step = |id: &'static str, icon: &'static str, label: &'static str, target: Option<NaiveDate>, cx: &mut Context<Self>| {
            let enabled = target.is_some();
            div()
                .id(id)
                .debug_selector(move || id.into())
                .role(gpui::Role::Button)
                .aria_label(label)
                .size(px(26.0))
                .rounded(control_radius(theme))
                .flex()
                .items_center()
                .justify_center()
                .when(enabled, |el| {
                    let accent = theme.accent;
                    el.cursor_pointer()
                        .hover(|s| s.bg(theme.element_hover))
                        .tab_index(0)
                        .focus_visible(move |s| s.bg(accent.opacity(0.18)))
                })
                .child(crate::icons::icon(icon).size(px(14.0)).text_color(if enabled { theme.text } else { theme.text_faint }))
                .when_some(target, |el, date| {
                    el.on_click(cx.listener(move |page, _, _, cx| page.set_date(Some(date), cx)))
                })
        };
        let date_label = current.map(view::short_date).unwrap_or_default();
        let title = if view.global { "Global briefing".to_owned() } else { view.kicker.split(" \u{b7} ").next().unwrap_or("Briefing").to_owned() + " \u{b7} Briefing" };
        let picker = div()
            .flex()
            .items_center()
            .gap(px(4.0))
            .child(step("briefing-day-older", crate::icons::ALT_ARROW_LEFT, "Older day", older, cx))
            .child(
                div()
                    .id("briefing-day-menu")
                    .debug_selector(|| "briefing-day-menu".into())
                    .role(gpui::Role::Button)
                    .px(px(10.0))
                    .py(px(4.0))
                    .rounded(control_radius(theme))
                    .border_1()
                    .border_color(theme.border)
                    .cursor_pointer()
                    .hover(|s| s.bg(theme.element_hover))
                    .text_color(theme.text)
                    .child(date_label)
                    .on_click(cx.listener(|page, _, _, cx| {
                        page.day_menu_open = !page.day_menu_open;
                        cx.notify();
                    })),
            )
            .child(step("briefing-day-newer", crate::icons::ALT_ARROW_RIGHT, "Newer day", newer, cx));
        let menu = self.day_menu_open.then(|| {
            div()
                .absolute()
                .top(px(34.0))
                .right_0()
                .w(px(200.0))
                .p(px(4.0))
                .rounded(panel_radius(theme))
                .border_1()
                .border_color(theme.border)
                .bg(theme.surface_raised)
                .shadow_md()
                .flex()
                .flex_col()
                .children(dates.iter().enumerate().map(|(index, (date, tone))| {
                    let date = *date;
                    let colour = match tone {
                        mast_proto::briefing::DayTone::Ok => theme.success,
                        mast_proto::briefing::DayTone::Partial => theme.warning,
                        mast_proto::briefing::DayTone::Failed => theme.danger,
                        mast_proto::briefing::DayTone::Unknown => theme.text_faint,
                    };
                    let selected = Some(date) == current;
                    div()
                        .id(("briefing-day", index))
                        .px(px(8.0))
                        .py(px(5.0))
                        .rounded(control_radius(theme))
                        .flex()
                        .items_center()
                        .gap(px(8.0))
                        .cursor_pointer()
                        .when(selected, |el| el.bg(theme.accent_wash))
                        .hover(|s| s.bg(theme.element_hover))
                        .child(div().size(px(7.0)).rounded_full().bg(colour))
                        .child(div().text_color(theme.text).child(view::short_date(date)))
                        .on_click(cx.listener(move |page, _, _, cx| page.set_date(Some(date), cx)))
                }))
        });
        div()
            .flex()
            .items_center()
            .justify_between()
            .gap(px(10.0))
            .child(div().text_color(theme.text_muted).child(title))
            .child(div().relative().child(picker).children(menu))
            .into_any_element()
    }

    fn render_ask(&self, ask: &AskView, theme: &Theme, layout: Density) -> AnyElement {
        let colour = theme.accent;
        let number = div()
            .flex_none()
            .size(px(if layout.dense { 24.0 } else { 30.0 }))
            .rounded_full()
            .bg(colour)
            .text_color(theme.on_accent)
            .flex()
            .items_center()
            .justify_center()
            .font_weight(gpui::FontWeight::EXTRA_BOLD)
            .child(ask.number.to_string());
        let selector = format!("briefing-ask-{}", ask.number);
        let mut meta = Vec::new();
        meta.extend(ask.source.clone());
        if ask.soft {
            meta.push("soft ask".into());
        } else if ask.card.is_some() {
            meta.push("Needs you card".into());
        }
        let hint = SharedString::from(ask.action_hint.clone());
        let buttons = ask.actions.iter().take(if layout.dense { 1 } else { 3 }).enumerate().map(|(index, label)| {
            let hint = hint.clone();
            let variant = if index == 0 { ButtonVariant::Primary } else { ButtonVariant::Secondary };
            crate::components::button_disabled(
                SharedString::from(format!("briefing-ask-{}-{index}", ask.number)),
                label.clone(),
                variant,
                ButtonSize::Sm,
                theme,
                true,
            )
            .tooltip(move |_, cx| cx.new(|_| crate::work_outline::chips::TextTooltip(hint.clone())).into())
        });
        card(theme)
            .debug_selector(move || selector.clone())
            .flex()
            .gap(px(14.0))
            .px(px(16.0))
            .py(px(if layout.dense { 8.0 } else { 14.0 }))
            .child(number)
            .child(
                div()
                    .flex_1()
                    .min_w_0()
                    .flex()
                    .flex_col()
                    .gap(px(4.0))
                    .child(div().font_weight(gpui::FontWeight::BOLD).text_color(theme.text).child(ask.title.clone()))
                    .when(!layout.dense, |el| {
                        el.children(ask.detail.clone().map(|d| div().text_color(theme.text_muted).child(d)))
                    })
                    .child(
                        div()
                            .flex()
                            .flex_wrap()
                            .items_center()
                            .gap(px(8.0))
                            .children(meta.into_iter().map(|m| chip(theme, m)))
                            .child(div().flex_1())
                            .children(buttons),
                    ),
            )
            .into_any_element()
    }

    fn render_space_row(&self, row: &SpaceRowView, theme: &Theme, cx: &mut Context<Self>) -> AnyElement {
        let id = row.space_id.clone();
        let selector = format!("briefing-space-{}", view::selector_key(&row.space_id));
        let ring = theme.accent;
        div()
            .id(SharedString::from(selector.clone()))
            .debug_selector(move || selector.clone())
            .role(gpui::Role::Button)
            .aria_label(format!("Open {}'s briefing", row.name))
            .cursor_pointer()
            .tab_index(0)
            .px(px(16.0))
            .py(px(12.0))
            .border_b_1()
            .border_color(theme.border)
            .hover(|s| s.bg(theme.element_hover))
            .focus_visible(move |s| s.bg(ring.opacity(0.12)))
            .flex()
            .items_center()
            .gap(px(12.0))
            .child(
                div()
                    .flex_1()
                    .min_w_0()
                    .flex()
                    .flex_col()
                    .gap(px(2.0))
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .gap(px(8.0))
                            .child(div().font_weight(gpui::FontWeight::BOLD).text_color(theme.text).child(row.name.clone()))
                            .child(muted(row.device.clone(), theme)),
                    )
                    .child(div().text_color(theme.text_muted).child(row.line.clone()))
                    .children(row.offline_note.clone().map(|n| muted(n, theme))),
            )
            .children(row.chips.iter().map(|c| chip(theme, c.clone())))
            .child(crate::icons::icon(crate::icons::ALT_ARROW_RIGHT).size(px(14.0)).text_color(theme.text_faint))
            .on_click(cx.listener(move |_, _, _, cx| cx.emit(BriefingPageEvent::Open(BriefingTarget::Space(id.clone())))))
            .into_any_element()
    }

    fn render_space_status(&self, status: &SpaceStatusView, theme: &Theme, layout: Density, cx: &mut Context<Self>) -> AnyElement {
        let (tone, lines, artifact) = match status {
            SpaceStatusView::Normal { project_lines, artifact, .. } => (Tone::Ok, project_lines.clone(), artifact.clone()),
            SpaceStatusView::NotYet => (Tone::Muted, vec![], None),
            SpaceStatusView::Off => (Tone::Muted, vec![], None),
            SpaceStatusView::Invalid => (Tone::Failed, vec![], None),
        };
        card(theme)
            .debug_selector(|| "briefing-space-status".into())
            .px(px(16.0))
            .py(px(12.0))
            .flex()
            .gap(px(12.0))
            .child(status_badge(Badge { tone, word: "" }, theme, layout))
            .child(
                div()
                    .flex_1()
                    .min_w_0()
                    .flex()
                    .flex_col()
                    .gap(px(4.0))
                    .children(status.title().map(|t| div().font_weight(gpui::FontWeight::BOLD).text_color(theme.text).child(t)))
                    .child(div().text_color(theme.text_muted).child(status.body()))
                    .children(lines.into_iter().map(|l| muted(l, theme)))
                    .when(layout.words, |el| {
                        el.child(muted(
                            "Only revisions written by a chat in the Space Manager role's chain count.",
                            theme,
                        ))
                    })
                    .children(artifact.map(|id| {
                        // A row, so the button keeps its own width.
                        div().flex().pt(px(4.0)).child(
                            button("briefing-space-status-open", "Open", ButtonVariant::Secondary, ButtonSize::Sm, theme)
                                .on_click(cx.listener(move |_, _, _, cx| {
                                    cx.emit(BriefingPageEvent::OpenArtifact(format!("mast-artifact:{id}")))
                                })),
                        )
                    })),
            )
            .into_any_element()
    }

    fn render_link(&self, id: SharedString, link: &LinkView, theme: &Theme, cx: &mut Context<Self>) -> AnyElement {
        let (url, text) = (link.url.clone(), link.text.clone());
        let label = if text.trim().is_empty() { url.clone() } else { text.clone() };
        let selector = id.to_string();
        // Vetted again at render, not only at click: a link that can never open
        // is drawn as plain text with the reason, so it doesn't look clickable.
        if let links::LinkDecision::Blocked { reason } = links::check(&url, &text, &self.trusted_hosts) {
            let reason = SharedString::from(reason);
            return div()
                .id(id)
                .debug_selector(move || selector.clone())
                .text_color(theme.text_muted)
                .line_through()
                .child(label)
                .tooltip(move |_, cx| cx.new(|_| crate::work_outline::chips::TextTooltip(reason.clone())).into())
                .into_any_element();
        }
        div()
            .id(id)
            .debug_selector(move || selector.clone())
            .role(gpui::Role::Link)
            .cursor_pointer()
            .text_color(theme.accent)
            .hover(|s| s.underline())
            .child(label)
            .on_click(cx.listener(move |page, _, _, cx| {
                cx.stop_propagation();
                page.activate_link(&url, &text, cx);
            }))
            .into_any_element()
    }

    fn render_run(&self, run: &RunLine, theme: &Theme) -> Div {
        let colour = if run.failed { theme.danger } else { theme.text_muted };
        div()
            .flex()
            .items_center()
            .gap(px(10.0))
            .py(px(3.0))
            .child(div().w(px(44.0)).flex_none().text_color(theme.text_muted).child(run.time.clone()))
            .child(
                div()
                    .flex_1()
                    .min_w_0()
                    .text_color(colour)
                    .child(match (run.state, &run.detail) {
                        (Some(state), Some(detail)) => format!("{state} \u{b7} {detail}"),
                        (Some(state), None) => state.to_owned(),
                        (None, Some(detail)) => detail.clone(),
                        (None, None) => "Quiet".to_owned(),
                    }),
            )
    }

    fn render_runs(&self, key: &str, runs: &RunListView, device_id: String, task_id: String, theme: &Theme, cx: &mut Context<Self>) -> Div {
        let mut list = div().flex().flex_col().gap(px(2.0)).child(muted("Runs today", theme));
        if let Some(gap) = &runs.gap {
            let (task, device) = (task_id.clone(), device_id.clone());
            let selector = format!("briefing-gap-{key}");
            list = list.child(
                div()
                    .debug_selector(move || selector.clone())
                    .relative()
                    .overflow_hidden()
                    .rounded(control_radius(theme))
                    .border_1()
                    .border_dashed()
                    .border_color(theme.border_strong)
                    .bg(theme.surface)
                    .child(hatching(theme.border.opacity(0.7)))
                    .child(
                        div()
                            .relative()
                            .m(px(6.0))
                            .px(px(10.0))
                            .py(px(8.0))
                            .rounded(control_radius(theme))
                            .bg(theme.surface_raised.opacity(0.92))
                            .flex()
                            .flex_col()
                            .gap(px(2.0))
                            .child(div().font_weight(gpui::FontWeight::BOLD).text_color(theme.text).child(gap.title.clone()))
                            .children(gap.lines.iter().map(|l| muted(l.clone(), theme)))
                            .child(
                                div()
                                    .id(SharedString::from(format!("briefing-gap-history-{key}")))
                                    .cursor_pointer()
                                    .text_color(theme.accent)
                                    .hover(|s| s.underline())
                                    .child(gap.history.clone())
                                    .on_click(cx.listener(move |_, _, _, cx| {
                                        cx.stop_propagation();
                                        cx.emit(BriefingPageEvent::OpenRunHistory {
                                            task_id: task.clone(),
                                            device_id: device.clone(),
                                        })
                                    })),
                            ),
                    ),
            );
        }
        for entry in &runs.entries {
            match entry {
                RunEntry::Run(run) => list = list.child(self.render_run(run, theme)),
                RunEntry::Quiet { key: group, range, count, runs } => {
                    let open = self.open_quiet_groups.contains(group);
                    let group_key = group.clone();
                    let selector = format!("briefing-quiet-runs-{}", view::selector_key(group));
                    list = list.child(
                        focus_ring(
                            div()
                                .id(SharedString::from(selector.clone()))
                                .debug_selector(move || selector.clone())
                                .role(gpui::Role::Button)
                                .aria_label(format!("{range}: {count} quiet runs"))
                                .aria_expanded(open)
                                .tab_index(0),
                            theme,
                        )
                            .cursor_pointer()
                            .rounded(control_radius(theme))
                            .hover(|s| s.bg(theme.element_hover))
                            .py(px(3.0))
                            .flex()
                            .items_center()
                            .gap(px(10.0))
                            .child(div().text_color(theme.text_muted).child(format!("{range} \u{b7} {count} quiet runs")))
                            .child(div().flex_1())
                            .child(muted(if open { "Hide" } else { "Show" }, theme))
                            .on_click(cx.listener(move |page, _, _, cx| {
                                cx.stop_propagation();
                                page.toggle_quiet_group(&group_key, cx);
                            })),
                    );
                    if open {
                        list = list.child(div().pl(px(16.0)).children(runs.iter().map(|r| self.render_run(r, theme))));
                    }
                }
            }
        }
        list.children(runs.footer.clone().map(|f| muted(f, theme)))
    }

    fn render_section(&self, section: &SectionView, slim: bool, theme: &Theme, layout: Density, window: &Window, cx: &mut Context<Self>) -> AnyElement {
        let open = self.open_sections.contains(&section.key);
        let key = section.key.clone();
        let sel = view::selector_key(&section.key);
        let selector = format!("briefing-section-{sel}");
        let name_row = div()
            .flex()
            .items_center()
            .gap(px(8.0))
            .child(div().font_weight(gpui::FontWeight::BOLD).text_color(theme.text).child(section.name.clone()))
            .when(layout.words, |el| el.child(div().text_color(tone_colour(section.badge.tone, theme)).child(section.badge.word)))
            .children(section.device.clone().map(|d| chip(theme, d)));
        let show_headline = open || !layout.dense;
        let header = focus_ring(
            div()
                .id(SharedString::from(selector.clone()))
                .debug_selector(move || selector.clone())
                .role(gpui::Role::Button)
                .aria_label(format!("{}: {}", section.name, section.badge.word))
                .aria_expanded(open)
                .tab_index(0),
            theme,
        )
            .rounded(panel_radius(theme))
            .cursor_pointer()
            // 2 px less than the design's padding: the focus ring's border takes it.
            .px(px(if slim { 10.0 } else { 14.0 }))
            .py(px(if slim { 4.0 } else { 10.0 }))
            .hover(|s| s.bg(theme.element_hover))
            .flex()
            .gap(px(12.0))
            .child(status_badge(section.badge, theme, layout))
            .child(
                div()
                    .flex_1()
                    .min_w_0()
                    .flex()
                    .flex_col()
                    .gap(px(2.0))
                    .child(name_row)
                    .when(show_headline, |el| el.child(div().text_color(theme.text_muted).child(section.headline.clone())))
                    .when(!slim && !section.chips.is_empty(), |el| {
                        el.child(div().flex().flex_wrap().gap(px(6.0)).children(section.chips.iter().map(|c| chip(theme, c.clone()))))
                    }),
            )
            .children(section.time.clone().map(|t| div().flex_none().text_color(theme.text_muted).child(t)))
            .on_click(cx.listener(move |page, _, _, cx| page.toggle_section(&key, cx)));
        let mut container = div().flex().flex_col().child(header);
        if !slim || open {
            container = if slim { container } else { card(theme).overflow_hidden().flex().flex_col().child(container) };
        }
        if open {
            let mut body = div().px(px(16.0)).pb(px(12.0)).pl(px(52.0)).flex().flex_col().gap(px(8.0));
            body = body.children(section.reason.clone().map(|r| div().text_color(theme.text).child(r)));
            body = body.children(section.dependency_note.clone().map(|n| muted(n, theme)));
            if let Some(text) = &section.body {
                body = body.child(self.render_body(&sel, text, theme, window, cx));
                if section.body_truncated {
                    body = body.child(muted("The report is longer; open the full report to read it all.", theme));
                }
            }
            if !section.links.is_empty() {
                body = body.child(div().flex().flex_wrap().gap(px(12.0)).children(section.links.iter().enumerate().map(|(i, link)| {
                    self.render_link(SharedString::from(format!("briefing-link-{sel}-{i}")), link, theme, cx)
                })));
            }
            let has_runs = section.runs.gap.is_some() || section.runs.entries.len() > 1;
            if has_runs {
                body = body.child(self.render_runs(
                    &sel,
                    &section.runs,
                    section.task.device_id.clone(),
                    section.task.task_id.clone(),
                    theme,
                    cx,
                ));
            }
            let mut footer = div().flex().items_center().gap(px(10.0));
            if layout.words || !slim {
                footer = footer.children(section.provenance.clone().map(|p| muted(p, theme)));
            }
            footer = footer.child(div().flex_1());
            if let Some(artifact) = section.artifact.clone() {
                let id = SharedString::from(format!("briefing-open-report-{sel}"));
                let offline = section.artifact_device.as_deref().filter(|device| {
                    !self.state.read(cx).device_online(device, chrono::Utc::now())
                });
                footer = footer.child(match offline {
                    // The report lives on that device: nothing can fetch it now.
                    Some(device) => {
                        let name = self.state.read(cx).device_name(device).unwrap_or(device).to_owned();
                        let hint = SharedString::from(format!("{name} is offline, so its report can't be opened now"));
                        crate::components::button_disabled(id, "Open full report", ButtonVariant::Secondary, ButtonSize::Sm, theme, true)
                            .tooltip(move |_, cx| cx.new(|_| crate::work_outline::chips::TextTooltip(hint.clone())).into())
                    }
                    None => button(id, "Open full report", ButtonVariant::Secondary, ButtonSize::Sm, theme).on_click(
                        cx.listener(move |_, _, _, cx| {
                            cx.emit(BriefingPageEvent::OpenArtifact(format!("mast-artifact:{artifact}")))
                        }),
                    ),
                });
            }
            container = container.child(body.child(footer));
        }
        container.into_any_element()
    }

    /// A digest body is untrusted run output: it renders as Markdown where only
    /// the engine's allowlisted inline tags format (other HTML shows as text),
    /// and every link goes through [`BriefingPage::activate_link`] so the
    /// look-alike check and the trusted-hosts list apply.
    fn render_body(&self, task_id: &str, text: &str, theme: &Theme, window: &Window, cx: &mut Context<Self>) -> AnyElement {
        let tree = crate::markdown::parser::parse_report(text);
        let mut options = crate::markdown::render::RenderOptions::settled(format!("briefing-body-{task_id}").into());
        options.link = Some(self.body_link_ui(cx));
        let selector = format!("briefing-body-{task_id}");
        div()
            .debug_selector(move || selector.clone())
            .text_color(theme.text)
            .child(crate::markdown::render::render_tree(&tree, &options, theme, window, &|_| None))
            .into_any_element()
    }

    /// The Quiet line (mockup 3 A): one slim dashed row. The whole row is the
    /// click target; Enter or Space toggles it when focused.
    fn render_quiet(&self, quiet: &QuietView, theme: &Theme, layout: Density, window: &Window, cx: &mut Context<Self>) -> AnyElement {
        let open = self.quiet_open;
        let line = if layout.dense { quiet.compact_line.clone() } else { quiet.line.clone() };
        let focused = self.quiet_focus.is_focused(window);
        let row = div()
            .id("briefing-quiet")
            .debug_selector(|| "briefing-quiet".into())
            .track_focus(&self.quiet_focus)
            .role(gpui::Role::Button)
            .aria_label(format!("Quiet: {line}"))
            .aria_expanded(open)
            .cursor_pointer()
            .px(px(14.0))
            .py(px(7.0))
            .rounded(panel_radius(theme))
            .border_1()
            .border_dashed()
            .border_color(if focused { theme.accent } else { theme.border_strong })
            .hover(|s| s.bg(theme.element_hover))
            .flex()
            .items_center()
            .gap(px(8.0))
            .child(
                crate::icons::icon(if open { crate::icons::ALT_ARROW_DOWN } else { crate::icons::ALT_ARROW_RIGHT })
                    .size(px(12.0))
                    .text_color(theme.text_muted),
            )
            .child(div().font_weight(gpui::FontWeight::BOLD).text_color(theme.text_muted).child("Quiet"))
            .child(quiet_line(quiet, line, layout, theme))
            .on_click(cx.listener(|page, _, window, cx| {
                page.quiet_focus.focus(window, cx);
                page.toggle_quiet(cx);
            }))
            .on_key_down(cx.listener(|page, event: &KeyDownEvent, _, cx| {
                if matches!(event.keystroke.key.as_str(), "enter" | "space") {
                    cx.stop_propagation();
                    // Holding the key must not flap the row open and shut.
                    if event.is_held {
                        return;
                    }
                    page.toggle_quiet(cx);
                }
            }));
        let mut column = div().flex().flex_col().gap(px(4.0)).child(row);
        if open {
            column = column.child(
                card(theme).overflow_hidden().flex().flex_col().children(
                    quiet.sections.iter().map(|section| self.render_section(section, true, theme, layout, window, cx)),
                ),
            );
        }
        column.into_any_element()
    }

    fn render_confirm(&self, confirm: &links::Confirm, theme: &Theme, cx: &mut Context<Self>) -> AnyElement {
        let warnings = confirm.warnings.iter().map(|w| {
            let colour = if w.severe() { theme.danger } else { theme.warning };
            div()
                .flex()
                .items_start()
                .gap(px(8.0))
                .px(px(10.0))
                .py(px(6.0))
                .rounded(control_radius(theme))
                .bg(colour.opacity(0.1))
                .child(crate::icons::icon(crate::icons::DANGER_TRIANGLE).flex_none().mt(px(3.0)).size(px(14.0)).text_color(colour))
                .child(div().flex_1().min_w_0().text_color(colour).child(w.message(&confirm.host)))
        });
        let dialog = div()
            .debug_selector(|| "briefing-link-confirm".into())
            .w(px(480.0))
            .p(px(20.0))
            .rounded(panel_radius(theme))
            .border_1()
            .border_color(theme.border)
            .bg(theme.surface_raised)
            .shadow_lg()
            .flex()
            .flex_col()
            .gap(px(12.0))
            .child(div().text_size(type_size(theme, |roles| roles.title, 16.0)).font_weight(gpui::FontWeight::BOLD).text_color(theme.text).child("Open this link in your browser?"))
            .child(
                div()
                    .px(px(10.0))
                    .py(px(8.0))
                    .rounded(control_radius(theme))
                    .bg(theme.surface)
                    .text_color(theme.text_muted)
                    .flex()
                    .flex_wrap()
                    .child(confirm.before_host.clone())
                    .child(div().font_weight(gpui::FontWeight::BOLD).text_color(theme.text).child(confirm.host.clone()))
                    .child(confirm.after_host.clone()),
            )
            .children(warnings)
            .child(
                div()
                    .flex()
                    .items_center()
                    .gap(px(8.0))
                    .when(confirm.can_trust, |el| {
                        el.child(
                            button("briefing-link-trust", "Don't ask again for this host", ButtonVariant::Ghost, ButtonSize::Sm, theme)
                                .on_click(cx.listener(|page, _, _, cx| page.confirm_open(true, cx))),
                        )
                    })
                    .child(div().flex_1())
                    .child(
                        button("briefing-link-copy", "Copy", ButtonVariant::Secondary, ButtonSize::Sm, theme)
                            .on_click(cx.listener(|page, _, _, cx| page.copy_confirm(cx))),
                    )
                    .child(
                        button("briefing-link-cancel", "Cancel", ButtonVariant::Secondary, ButtonSize::Sm, theme)
                            .on_click(cx.listener(|page, _, _, cx| {
                                page.confirm = None;
                                cx.notify();
                            })),
                    )
                    .child(
                        button("briefing-link-open", "Open in browser", ButtonVariant::Primary, ButtonSize::Sm, theme)
                            .on_click(cx.listener(|page, _, _, cx| page.confirm_open(false, cx))),
                    ),
            );
        div()
            .absolute()
            .inset_0()
            .bg(gpui::black().opacity(0.25))
            .flex()
            .items_center()
            .justify_center()
            .child(dialog)
            .into_any_element()
    }
}

impl Render for BriefingPage {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = Theme::of(cx).clone();
        let layout = Density::of(&theme);
        let mut page = div().w_full().max_w(px(860.0)).mx_auto().px(px(24.0)).py(px(20.0)).flex().flex_col().gap(px(12.0));
        let Some(view) = self.view_model(cx) else {
            let text = match (&self.error, self.loading) {
                (Some(error), _) => error.clone(),
                (None, true) => "Reading the briefing\u{2026}".into(),
                (None, false) => "There's no briefing to show yet.".into(),
            };
            return div()
                .id("briefing-page")
                .size_full()
                .bg(theme.bg)
                .child(page.child(muted(text, &theme)))
                .into_any_element();
        };
        page = page.child(self.render_header(&view, &theme, cx));
        let headline = div()
            .id("briefing-headline")
            .debug_selector(|| "briefing-headline".into())
            .role(gpui::Role::Group)
            .aria_label(format!("{} {}", view.greeting, view.need_line))
            .text_size(type_size(&theme, |roles| roles.display, if layout.dense { 22.0 } else { 28.0 }))
            .font_weight(gpui::FontWeight::BOLD)
            .text_color(theme.text)
            .flex()
            .flex_wrap()
            .gap_x(px(8.0))
            .child(view.greeting.clone())
            .child(div().text_color(theme.accent).child(view.need_line.clone()));
        page = page
            .child(
                div()
                    .text_size(type_size(&theme, |roles| roles.label, 12.0))
                    .font_weight(gpui::FontWeight::BOLD)
                    .text_color(theme.accent)
                    .child(view.kicker.to_uppercase()),
            )
            .child(headline)
            .when(!view.summary.is_empty(), |el| {
                el.child(div().debug_selector(|| "briefing-summary".into()).text_color(theme.text_muted).child(view.summary.clone()))
            });
        if view.global && layout.help {
            page = page.child(
                card(&theme).px(px(14.0)).py(px(10.0)).text_color(theme.text_muted).child(
                    "What this is. One row per Space that has its briefing turned on and \u{201c}Include in global\u{201d} set. Click a row to open that Space's briefing. The asks below are deduplicated across Spaces.",
                ),
            );
        }
        if let Some(empty) = &view.empty {
            page = page.child(card(&theme).px(px(16.0)).py(px(14.0)).text_color(theme.text_muted).child(empty.clone()));
        }
        if !view.asks.is_empty() {
            page = page.child(heading("Needs you", &theme));
            page = page.children(view.asks.iter().map(|ask| self.render_ask(ask, &theme, layout)));
            if view.more_asks > 0 {
                page = page.child(muted(format!("+{} more", view.more_asks), &theme));
            }
        }
        if !view.spaces.is_empty() {
            page = page.child(heading("Spaces", &theme)).child(
                card(&theme).overflow_hidden().flex().flex_col().children(view.spaces.iter().map(|row| self.render_space_row(row, &theme, cx))),
            );
        }
        if let Some(status) = &view.space_status {
            page = page.child(heading("Space status", &theme)).child(self.render_space_status(status, &theme, layout, cx));
        }
        if !view.sections.is_empty() {
            page = page.child(heading(if view.global { "Global tasks" } else { "Tasks" }, &theme));
            page = page.children(view.sections.iter().map(|section| self.render_section(section, false, &theme, layout, window, cx)));
        }
        if let Some(quiet) = &view.quiet {
            page = page.child(self.render_quiet(quiet, &theme, layout, window, cx));
        }
        if !view.not_running.is_empty() {
            page = page
                .child(heading("Not running", &theme))
                .children(view.not_running.iter().map(|line| muted(line.clone(), &theme)));
        }
        let toast = self.toast.clone().map(|text| {
            div()
                .debug_selector(|| "briefing-toast".into())
                .absolute()
                .bottom(px(20.0))
                .left_0()
                .right_0()
                .flex()
                .justify_center()
                .child(
                    div()
                        .id("briefing-toast")
                        .px(px(14.0))
                        .py(px(8.0))
                        .rounded(panel_radius(&theme))
                        .bg(theme.surface_raised)
                        .border_1()
                        .border_color(theme.border)
                        .shadow_md()
                        .text_color(theme.text)
                        .cursor_pointer()
                        .child(text)
                        .on_click(cx.listener(|page, _, _, cx| {
                            page.toast = None;
                            cx.notify();
                        })),
                )
        });
        let confirm = self.confirm.clone().map(|c| self.render_confirm(&c, &theme, cx));
        div()
            .id("briefing-page")
            .debug_selector(|| "briefing-page".into())
            .relative()
            .size_full()
            .bg(theme.bg)
            .child(div().id("briefing-scroll").size_full().overflow_y_scroll().child(page))
            .children(toast)
            .children(confirm)
            .into_any_element()
    }
}

/// The Quiet line's text: each quiet task's phrase, with a fainter, wider
/// "·" between tasks than inside one (mockup 3 A), so the tasks read apart.
fn quiet_line(quiet: &QuietView, line: String, layout: Density, theme: &Theme) -> AnyElement {
    let row = div().flex_1().min_w_0().truncate().text_color(theme.text_muted);
    if layout.dense || quiet.phrases.is_empty() {
        return row.child(line).into_any_element();
    }
    let mut row = row.flex().items_center().gap(px(10.0));
    for (index, phrase) in quiet.phrases.iter().enumerate() {
        if index > 0 {
            row = row.child(div().flex_none().text_color(theme.text_faint).child("\u{b7}"));
        }
        row = row.child(div().flex_none().child(phrase.clone()));
    }
    row.into_any_element()
}

/// The body of a rail "Briefing" row (Global at the top of Overview, or
/// first under a Space): the title, an optional muted line (the date) and
/// an open-asks badge. Plain: the row carries no role stripe (D-68).
pub(crate) fn rail_body(key: &str, line: Option<String>, asks: usize, theme: &Theme) -> AnyElement {
    let badge_id = format!("{key}-asks");
    div()
        .flex_1()
        .min_w_0()
        .flex()
        .items_center()
        .gap(px(6.0))
        .child(
            crate::icons::icon(crate::icons::CALENDAR)
                .flex_none()
                .size(px(12.0))
                .text_color(theme.text_muted),
        )
        .child(div().flex_none().font_weight(gpui::FontWeight::SEMIBOLD).text_color(theme.text).child("Briefing"))
        .child(
            div()
                .flex_1()
                .min_w_0()
                .truncate()
                .text_color(theme.text_muted)
                .children(line.map(SharedString::from)),
        )
        .when(asks > 0, |el| {
            el.child(
                div()
                    .debug_selector(move || badge_id.clone())
                    .flex_none()
                    .px(px(6.0))
                    .rounded(control_radius(theme))
                    .bg(theme.accent)
                    .text_color(theme.on_accent)
                    .font_weight(gpui::FontWeight::BOLD)
                    .child(SharedString::from(asks.to_string())),
            )
        })
        .into_any_element()
}
