//! The Project section of Work Item Details: whether the item is a project,
//! the conversion and blueprint controls, the template review, and which
//! child gets the workers agents create without naming a parent (e.g.
//! "Tickets"). A child module of `details_panel`, so it uses the surface's
//! private state directly.
use gpui::{AnyElement, Context, div, prelude::*, px};
use mast_proto::{FieldPatch, ProjectCoordination, WorkItemChanges, WorkItemView, WorkOutlineSnapshot};

use super::WorkItemDetails;
use crate::components::SummaryChip;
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

// TODO(roles-variants): remove after David's pick
/// Dev-only picker styling switch: `MAST_ROLES_VARIANT` = 1, 2 or 3 (default 1).
fn roles_variant() -> u8 {
    static VARIANT: std::sync::OnceLock<u8> = std::sync::OnceLock::new();
    *VARIANT.get_or_init(|| match std::env::var("MAST_ROLES_VARIANT").ok().as_deref() {
        Some("2") => 2,
        Some("3") => 3,
        _ => 1,
    })
}

impl WorkItemDetails {
    /// The Coordination picker. Variant 1 is the plain button row; 2 adds a one-line
    /// description per mode and the disabled Coordinator option; 3 also frames the
    /// picker with a partial accent strip on the raised surface.
    fn render_coordination_picker(
        &mut self,
        item: &WorkItemView,
        snapshot: &WorkOutlineSnapshot,
        is_project: bool,
        theme: &crate::theme::Theme,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let variant = roles_variant();
        let coordination = item.effective_coordination(snapshot);
        let mut choices = div().flex().flex_wrap().gap(px(4.0));
        for (id, label, mode, selected) in [
            ("project-coordination-off", "Off", ProjectCoordination::Off,
                coordination == ProjectCoordination::Off),
            ("project-coordination-manager", "Manager", ProjectCoordination::Manager { delegate: true },
                matches!(coordination, ProjectCoordination::Manager { .. })),
        ] {
            choices = choices.child(
                crate::work_outline::hints::details_button(id, label, theme)
                    .when(selected, |button| button.border_color(theme.accent))
                    .debug_selector(move || id.into())
                    .on_click(cx.listener(move |this, _, _, cx| {
                        if !is_project || !selected {
                            this.set_coordination(mode, !is_project, cx);
                        }
                    })),
            );
        }
        if coordination == ProjectCoordination::Coordinator {
            choices = choices.child(crate::components::outline_secondary_text("Coordinator".into(), theme));
        }
        let mut picker = div().flex().flex_col().gap(px(4.0))
            .child(crate::components::outline_secondary_text("Coordination".into(), theme))
            .child(choices);
        if variant >= 2 {
            let blurb = match coordination {
                ProjectCoordination::Off => "No standing chat. You start workers yourself.",
                ProjectCoordination::Manager { .. } => "A Manager chat plans and delegates this project's work.",
                ProjectCoordination::Coordinator => "A Coordinator chat runs this project's work.",
            };
            picker = picker
                .child(crate::components::outline_secondary_text(blurb.into(), theme))
                .child(crate::components::outline_secondary_text(
                    "Coordinator: coming with Coordinator role".into(),
                    theme,
                ));
        }
        if variant >= 3 {
            let active = coordination != ProjectCoordination::Off;
            picker = picker
                .px(px(8.0))
                .py(px(6.0))
                .bg(theme.surface_raised)
                .border_l(px(3.0))
                .border_color(if active { theme.accent } else { theme.border });
        }
        picker.into_any_element()
    }
}
