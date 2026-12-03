//! The Space Manager chat's Details tab (Space Manager option C, stacked):
//! who holds the role, then Required Actions for the Space, the Space-root
//! instructions and, last (D-52), every project the role watches. The
//! project list is the "watching N projects" of Space settings → Roles.

use super::*;
use mast_theme::RoleColorKey;

/// White or black, whichever reads better on the role-coloured avatar.
fn on_fill(fill: gpui::Hsla) -> gpui::Hsla {
    let (white, black) = (gpui::white(), gpui::black());
    if crate::theme::contrast_ratio(white, fill) >= crate::theme::contrast_ratio(black, fill) { white } else { black }
}

impl WorkItemDetails {
    /// The embedded Space root: the Details tab beside the Space Manager's chat.
    pub(super) fn render_space_manager_details(
        &mut self,
        frame: gpui::Stateful<gpui::Div>,
        theme: &Theme,
        cx: &mut Context<Self>,
    ) -> gpui::Stateful<gpui::Div> {
        let label = self
            .state
            .read(cx)
            .space_row(&self.space_id)
            .map(|space| space.display_name().to_owned())
            .unwrap_or_default();
        let header = self.render_space_manager_header(&label, theme);
        let Some(snapshot) = self.snapshot.clone() else {
            return frame.child(header).child(
                crate::components::outline_detail_text("Loading…".into(), 12.0, theme.text_muted, theme).px(px(16.0)),
            );
        };
        // Required Actions first, under the header; the projects last (D-52).
        let sections = vec![
            self.render_required_actions_section(&snapshot, theme, cx),
            self.render_instructions_section(None, &snapshot, theme, cx),
            Some(self.render_space_manager_projects(&snapshot, theme, cx)),
        ];
        frame.child(
            crate::components::outline_details_body(theme)
                .debug_selector(|| "space-manager-details".into())
                .child(header)
                .children(sections.into_iter().flatten()),
        )
    }

    /// The header card: the role, its Space and sandbox, and the chat's state.
    fn render_space_manager_header(&self, label: &str, theme: &Theme) -> gpui::Div {
        let colour = theme.role_strip(RoleColorKey::SpaceManager);
        let status = self
            .role_chat_id
            .as_deref()
            .and_then(|id| self.chats.iter().find(|chat| chat.id == id))
            .map(|chat| chat.status);
        let state = match status {
            Some(mast_proto::ChatIndicator::Working) => "Working",
            Some(mast_proto::ChatIndicator::AwaitingInput) => "Needs you",
            Some(mast_proto::ChatIndicator::Errored) => "Error",
            Some(_) => "Idle",
            None => "Not started",
        };
        let sub = if label.is_empty() {
            "Read-only sandbox \u{b7} Space-wide rights".to_owned()
        } else {
            format!("{label} \u{b7} read-only sandbox \u{b7} Space-wide rights")
        };
        div()
            .debug_selector(|| "space-manager-details-header".into())
            .relative()
            .flex()
            .items_center()
            .gap(px(10.0))
            .pl(px(14.0))
            .pr(px(8.0))
            .py(px(8.0))
            .children(crate::components::role_accent_strip(colour, theme))
            .child(
                div()
                    .flex_none()
                    .size(px(34.0))
                    .rounded_full()
                    .bg(colour)
                    .flex()
                    .items_center()
                    .justify_center()
                    .child(
                        crate::icons::icon(crate::icons::SHIELD)
                            .size(px(18.0))
                            .text_color(on_fill(colour)),
                    ),
            )
            .child(
                div()
                    .flex_1()
                    .min_w_0()
                    .flex()
                    .flex_col()
                    .child(
                        div()
                            .font_weight(gpui::FontWeight::BOLD)
                            .text_color(theme.text)
                            .child("Space Manager"),
                    )
                    .child(
                        div()
                            .truncate()
                            .text_size(crate::typography::ui_rems(crate::typography::CAPTION_SIZE))
                            .text_color(theme.text_muted)
                            .child(SharedString::from(sub)),
                    ),
            )
            .child(
                div()
                    .id("space-manager-details-state")
                    .debug_selector(|| "space-manager-details-state".into())
                    .flex_none()
                    .text_size(crate::typography::ui_rems(crate::typography::CAPTION_SIZE))
                    .text_color(theme.text_muted)
                    .child(state),
            )
    }

    /// Every project the role watches (the same list as "watching N
    /// projects"), with its coordination; a click opens the project.
    fn render_space_manager_projects(
        &mut self,
        snapshot: &Arc<WorkOutlineSnapshot>,
        theme: &Theme,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let projects: Vec<(String, String, &'static str)> =
            crate::settings::space_manager::watched_projects(snapshot)
                .map(|item| {
                    let mode = match item.effective_coordination(snapshot) {
                        mast_proto::ProjectCoordination::Manager { .. } => "Manager",
                        mast_proto::ProjectCoordination::Coordinator => "Coordinator",
                        _ => "off",
                    };
                    (item.id.clone(), item.title.clone(), mode)
                })
                .collect();
        let count = crate::settings::space_manager::watching_label(projects.len());
        let chip = crate::components::SummaryChip::neutral(count);
        let space_id = self.space_id.clone();
        self.section("space-manager-projects", "All projects", vec![chip], false, theme, cx, move |_, cx| {
            if projects.is_empty() {
                return crate::components::outline_detail_text(
                    "No projects yet: the Space Manager watches every project in this Space.".into(),
                    12.0,
                    theme.text_muted,
                    theme,
                )
                .into_any_element();
            }
            div()
                .debug_selector(|| "space-manager-projects".into())
                .flex()
                .flex_col()
                .gap(px(2.0))
                .children(projects.into_iter().map(|(item_id, title, mode)| {
                    let selector = format!("space-manager-project-{item_id}");
                    let open = (space_id.clone(), item_id.clone());
                    div()
                        .id(SharedString::from(selector.clone()))
                        .debug_selector(move || selector.clone())
                        .flex()
                        .items_center()
                        .gap(px(6.0))
                        .px(px(4.0))
                        .py(px(3.0))
                        .rounded(px(Theme::CONTROL_RADIUS))
                        .cursor_pointer()
                        .hover(|el| el.bg(theme.element_hover))
                        .child(crate::icons::icon(crate::icons::FOLDER).size(px(13.0)).text_color(theme.text_muted))
                        .child(
                            div()
                                .flex_1()
                                .min_w_0()
                                .truncate()
                                .text_color(theme.text)
                                .child(SharedString::from(title)),
                        )
                        .child(
                            div()
                                .flex_none()
                                .text_size(crate::typography::ui_rems(crate::typography::CAPTION_SIZE))
                                .text_color(match mode {
                                    "Manager" => theme.identity_foreground(theme.role_strip(RoleColorKey::ProjectManager)),
                                    "Coordinator" => theme.identity_foreground(theme.role_strip(RoleColorKey::Coordinator)),
                                    _ => theme.text_faint,
                                })
                                .child(mode),
                        )
                        .on_click(cx.listener(move |_, _, _, cx| {
                            cx.emit(DetailsEvent::OpenItem {
                                space_id: open.0.clone(),
                                item_id: open.1.clone(),
                            });
                        }))
                }))
                .into_any_element()
        })
    }
}
