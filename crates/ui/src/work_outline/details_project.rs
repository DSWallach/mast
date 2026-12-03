//! The Project section of Work Item Details: whether the item is a project,
//! the conversion and blueprint controls, the template review, and which
//! child gets the workers agents create without naming a parent (e.g.
//! "Tickets"). A child module of `details_panel`, so it uses the surface's
//! private state directly.
use gpui::{AnyElement, Context, Hsla, div, prelude::*, px};
use mast_proto::{FieldPatch, ProjectCoordination, WorkItemChanges, WorkItemView, WorkOutlineSnapshot};
use mast_theme::RoleColorKey;

use super::WorkItemDetails;
use crate::components::{SummaryChip, outline_detail_text};
use crate::icons;
use crate::theme::Theme;

impl WorkItemDetails {
    /// Mark or unmark this item as a project.
    pub(crate) fn set_project(&mut self, is_project: bool, cx: &mut Context<Self>) {
        self.update_item(
            "project",
            WorkItemChanges {
                is_project: Some(is_project),
                coordination: is_project.then_some(ProjectCoordination::Off),
                ..Default::default()
            },
            cx,
            |_| {},
        );
    }

    fn set_coordination(
        &mut self,
        coordination: ProjectCoordination,
        make_project: bool,
        cx: &mut Context<Self>,
    ) {
        self.update_item(
            "project-coordination",
            WorkItemChanges {
                is_project: make_project.then_some(true),
                coordination: Some(coordination),
                ..Default::default()
            },
            cx,
            |_| {},
        );
    }

    /// Choose (or clear) the project's worker destination.
    pub(crate) fn set_worker_destination(
        &mut self,
        destination: Option<String>,
        cx: &mut Context<Self>,
    ) {
        self.update_item(
            "worker-destination",
            WorkItemChanges {
                worker_destination: match destination {
                    Some(id) => FieldPatch::Set(id),
                    None => FieldPatch::Clear,
                },
                ..Default::default()
            },
            cx,
            |_| {},
        );
    }

    /// "Project": whether the item is one, and which child gets the workers
    /// agents create without naming a parent (e.g. "Tickets"). It stays open
    /// while the conversion wizard, the blueprint prompt or a template review
    /// for this item is open, so a menu action never lands in a closed section.
    pub(super) fn render_project_section(
        &mut self,
        item: &WorkItemView,
        snapshot: &WorkOutlineSnapshot,
        theme: &Theme,
        cx: &mut Context<Self>,
    ) -> Option<AnyElement> {
        let is_project = item.is_project;
        let forced_open = self.templates.prompt.is_some()
            || self.templates.convert.as_ref().is_some_and(|state| state.item_id == item.id)
            || self.templates.review.as_ref().is_some_and(|state| state.item_id == item.id);
        let summary = vec![SummaryChip::neutral(if is_project { "project" } else { "not a project" })];
        Some(self.section("project", "Project", summary, forced_open, theme, cx, move |this, cx| {
            let mut section = crate::components::outline_detail_section(theme).child(
                crate::components::outline_detail_row(theme)
                    .child(
                        crate::work_outline::hints::details_button(
                            "work-item-project-toggle",
                            if is_project {
                                "Not a project"
                            } else {
                                "Mark as project"
                            },
                            theme,
                        )
                        .debug_selector(|| "work-item-project-toggle".into())
                        .on_click(cx.listener(move |this, _, _, cx| this.set_project(!is_project, cx))),
                    )
                    .when(!is_project, |row| {
                        row.child(
                            crate::work_outline::hints::details_button(
                                "work-item-convert-project",
                                "Convert to project\u{2026}",
                                theme,
                            )
                            .debug_selector(|| "work-item-convert-project".into())
                            .on_click(cx.listener(|this, _, _, cx| this.begin_convert(cx))),
                        )
                    })
                    .child(
                        crate::work_outline::hints::details_button(
                            "work-item-save-template",
                            "Save as blueprint\u{2026}",
                            theme,
                        )
                        .debug_selector(|| "work-item-save-template".into())
                        .on_click(
                            cx.listener(|this, _, window, cx| this.begin_save_template(window, cx)),
                        ),
                    ),
            );
            for element in this.render_convert(item, theme, cx) {
                section = section.child(element);
            }
            // Any item can be saved as a template; the prompt shows here.
            for element in this.render_save_template(item, theme, cx) {
                section = section.child(element);
            }
            section = section.child(this.render_coordination_picker(item, snapshot, is_project, theme, cx));
            if !is_project {
                return section
                    .child(crate::components::outline_secondary_text(
                        "Chats inside a project can create and read items anywhere in it.".into(),
                        theme,
                    ))
                    .into_any_element();
            }
            for element in this.render_template_review(item, theme, cx) {
                section = section.child(element);
            }
            let current = item.worker_destination_id.clone();
            let mut buttons = div().flex().flex_wrap().gap(px(4.0));
            for (ix, child_id) in item.child_ids.iter().take(12).enumerate() {
                let Some(child) = snapshot.item(child_id) else {
                    continue;
                };
                let selected = current.as_deref() == Some(child_id.as_str());
                let id = child_id.clone();
                buttons = buttons.child(
                    crate::components::outline_destination_choice(ix, child.title.clone(), selected, theme)
                        .on_click(cx.listener(move |this, _, _, cx| {
                            let next = (!selected).then(|| id.clone());
                            this.set_worker_destination(next, cx)
                        })),
                );
            }
            section
                .child(crate::components::outline_secondary_text(
                    "Worker destination: where workers created by chats on this project go.".into(),
                    theme,
                ))
                .child(buttons)
                .into_any_element()
        }))
    }
}

/// One card of the Coordination picker.
#[derive(Debug, Clone, PartialEq)]
pub(super) struct CoordinationCard {
    /// The card's debug selector and element id.
    pub id: &'static str,
    pub title: &'static str,
    /// One line saying what the mode starts.
    pub line: &'static str,
    pub icon: &'static str,
    /// The mode the card saves.
    pub mode: ProjectCoordination,
    /// Whose colour the selected card's edge takes; `None` is neutral (Off).
    pub role: Option<RoleColorKey>,
    pub selected: bool,
}

/// The three cards (Off, Manager, Coordinator) for the current mode. Picking
/// Manager saves it with delegation on, as the as-built picker did.
pub(super) fn coordination_cards(current: ProjectCoordination) -> [CoordinationCard; 3] {
    [
        CoordinationCard {
            id: "project-coordination-off",
            title: "Off",
            line: "You start each worker yourself. No standing chat and no extra row.",
            icon: icons::CHECKLIST,
            mode: ProjectCoordination::Off,
            role: None,
            selected: current == ProjectCoordination::Off,
        },
        CoordinationCard {
            id: "project-coordination-manager",
            title: "Manager",
            line: "Starts a Manager chat that dispatches one worker per item and reports to you.",
            icon: icons::FILE_TREE,
            mode: ProjectCoordination::Manager { delegate: true },
            role: Some(RoleColorKey::ProjectManager),
            selected: matches!(current, ProjectCoordination::Manager { .. }),
        },
        CoordinationCard {
            id: "project-coordination-coordinator",
            title: "Coordinator",
            line: concat!(
                "Starts a Coordinator chat that dispatches workers and can also ",
                "land code itself."
            ),
            icon: icons::ACTION_BUILD,
            mode: ProjectCoordination::Coordinator,
            role: Some(RoleColorKey::Coordinator),
            selected: current == ProjectCoordination::Coordinator,
        },
    ]
}

/// The selected card's edge: the role's colour, or a neutral one for Off.
pub(super) fn coordination_card_edge(theme: &Theme, role: Option<RoleColorKey>) -> Hsla {
    match role {
        Some(key) => theme.role_strip(key),
        None => theme.text_muted,
    }
}

impl WorkItemDetails {
    /// The Coordination picker: three stacked role cards, one per mode. The
    /// selected card takes its role's colour as a left rail and border.
    /// The group is one tab stop, as for native radio buttons: Tab focuses
    /// it and the arrow keys pick the next or previous card.
    fn render_coordination_picker(
        &mut self,
        item: &WorkItemView,
        snapshot: &WorkOutlineSnapshot,
        is_project: bool,
        theme: &Theme,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let cards = coordination_cards(item.effective_coordination(snapshot));
        let radius = px(theme.ui_style.tokens.control_radius.unwrap_or(6.0) + 2.0);
        // The focus ring wraps the cards; the icon chip sits just inside them.
        let group_radius = radius + px(2.0);
        let chip_radius = radius - px(1.0);
        let accent = theme.accent;
        let current = cards.iter().position(|card| card.selected).unwrap_or(0);
        let modes = cards.each_ref().map(|card| card.mode);
        let mut list = div()
            .id("project-coordination")
            .debug_selector(|| "project-coordination".into())
            .role(gpui::Role::RadioGroup)
            .aria_label("Coordination")
            .tab_index(0)
            .flex()
            .flex_col()
            .gap(px(6.0))
            .p(px(2.0))
            .rounded(group_radius)
            .border_1()
            .border_color(gpui::transparent_black())
            .focus_visible(move |style| style.border_color(accent))
            .on_key_down(cx.listener(move |this, event: &gpui::KeyDownEvent, _, cx| {
                // Leave modified arrows (e.g. shortcuts) to the rest of the window.
                if event.keystroke.modifiers.modified() {
                    return;
                }
                let target = match event.keystroke.key.as_str() {
                    "up" | "left" => current.checked_sub(1),
                    "down" | "right" => Some(current + 1).filter(|next| *next < modes.len()),
                    _ => return,
                };
                cx.stop_propagation();
                if let Some(target) = target {
                    this.set_coordination(modes[target], !is_project, cx);
                }
            }));
        for (ix, card) in cards.iter().enumerate() {
            let selected = card.selected;
            let mode = card.mode;
            let edge = coordination_card_edge(theme, card.role);
            let id = card.id;
            let icon_colour = if card.role.is_some() { edge } else { theme.text_muted };
            list = list.child(
                div()
                    .id(id)
                    .debug_selector(move || id.into())
                    .role(gpui::Role::RadioButton)
                    .aria_label(card.title)
                    .aria_description(card.line)
                    .aria_selected(selected)
                    .aria_position_in_set(ix + 1)
                    .aria_size_of_set(cards.len())
                    .w_full()
                    .flex()
                    .overflow_hidden()
                    .rounded(radius)
                    .border_1()
                    .border_color(if selected { edge } else { theme.border })
                    .bg(theme.surface_card)
                    .cursor_pointer()
                    .hover(|el| el.bg(theme.element_hover))
                    .child(div().w(px(3.0)).flex_none().when(selected, |rail| rail.bg(edge)))
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .flex()
                            .items_center()
                            .gap(px(10.0))
                            .px(px(10.0))
                            .py(px(8.0))
                            .child(
                                div()
                                    .size(px(30.0))
                                    .flex_none()
                                    .flex()
                                    .items_center()
                                    .justify_center()
                                    .rounded(chip_radius)
                                    .bg(icon_colour.opacity(0.14))
                                    .child(
                                        icons::icon(card.icon)
                                            .size(px(17.0))
                                            .text_color(icon_colour),
                                    ),
                            )
                            .child(
                                div()
                                    .flex_1()
                                    .min_w_0()
                                    .flex()
                                    .flex_col()
                                    .gap(px(2.0))
                                    .child(
                                        outline_detail_text(
                                            card.title.into(),
                                            13.0,
                                            theme.text,
                                            theme,
                                        )
                                        .font_weight(gpui::FontWeight::SEMIBOLD),
                                    )
                                    .child(outline_detail_text(
                                        card.line.into(),
                                        11.5,
                                        theme.text_muted,
                                        theme,
                                    )),
                            )
                            .child(
                                div()
                                    .size(px(16.0))
                                    .flex_none()
                                    .flex()
                                    .items_center()
                                    .justify_center()
                                    .rounded_full()
                                    .border_1()
                                    .border_color(if selected { edge } else { theme.border_strong })
                                    .when(selected, |dot| {
                                        // The scenario reads the selection from this mark.
                                        dot.debug_selector(move || format!("{id}-selected"))
                                            .bg(edge)
                                            .child(
                                                icons::icon(icons::CHECK)
                                                    .size(px(11.0))
                                                    .text_color(theme.surface_card),
                                            )
                                    }),
                            ),
                    )
                    .on_click(cx.listener(move |this, _, _, cx| {
                        if !is_project || !selected {
                            this.set_coordination(mode, !is_project, cx);
                        }
                    })),
            );
        }
        div()
            .flex()
            .flex_col()
            .gap(px(4.0))
            .child(crate::components::outline_secondary_text("Coordination".into(), theme))
            .child(list)
            .into_any_element()
    }
}

#[cfg(test)]
#[path = "details_project_tests.rs"]
mod tests;
