//! The Space Manager chat's Details tab (Space Manager option C, stacked):
//! who holds the role, then Required Actions for the Space first, the
//! built-in Space Manager instructions (read-only, folded) above the
//! Space-root ones, every project the role watches (the "watching N
//! projects" of Space settings → Roles) and, last (D-52), Coordination: the
//! connector role tree (D-47) with the Space Manager at its root.

use super::role_tree_section::{MAX_DEPTH, RoleTreeNode, TreeRole};
use super::*;
use mast_theme::RoleColorKey;

/// The Space Manager's role tree: the role at the root, each watched
/// project's Manager or Coordinator beneath it, and their Leads below.
/// Workers, Reviewers and Verifiers stay in their project's own tree. Empty
/// while the Space has no Space Manager.
pub(crate) fn space_manager_role_nodes(
    snapshot: &WorkOutlineSnapshot,
    space_id: &str,
    title: &str,
    digests: &[mast_proto::LeadDigest],
    chats: &[OutlineChat],
    launch_roles: &HashMap<String, TreeRole>,
    self_chat: Option<&str>,
) -> Vec<RoleTreeNode> {
    let tree = |item_id: &str| {
        super::role_tree_section::role_tree_nodes(snapshot, item_id, digests, chats, launch_roles, self_chat)
    };
    let Some(mut root) = tree(space_id).into_iter().find(|node| node.depth == 0 && node.role == TreeRole::SpaceManager)
    else {
        return Vec::new();
    };
    root.title = title.to_owned();
    let mut nodes = vec![root];
    // A project nested in another lists its parent's roles too; each role
    // shows once, under the first project that reaches it.
    let mut seen = HashSet::new();
    for project in crate::settings::space_manager::watched_projects(snapshot) {
        for mut node in tree(&project.id) {
            let kept = matches!(node.role, TreeRole::Manager | TreeRole::Coordinator | TreeRole::Lead);
            let key = (node.role.slug(), node.chat_id.clone(), node.title.clone());
            if !kept || node.depth + 1 >= MAX_DEPTH || !seen.insert(key) {
                continue;
            }
            node.depth += 1;
            nodes.push(node);
        }
    }
    nodes
}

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
        // Required Actions first, under the header; Coordination last (D-52).
        let nodes = space_manager_role_nodes(
            &snapshot,
            &self.space_id,
            if label.is_empty() { "Space Manager" } else { &label },
            &self.swarm.digests,
            &self.chats,
            &super::role_tree_section::launch_role_map(&self.state.read(cx).chats),
            self.role_chat_id.as_deref(),
        );
        let sections = vec![
            self.render_required_actions_section(&snapshot, theme, cx),
            Some(self.render_space_manager_instructions(theme, cx)),
            self.render_instructions_section(None, &snapshot, theme, cx),
            Some(self.render_space_manager_projects(&snapshot, theme, cx)),
            self.render_coordination_item(&nodes, theme, cx),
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

    /// The built-in Space Manager instructions, read-only and folded until
    /// opened; they come before, and give way to, the Space-root ones.
    fn render_space_manager_instructions(&mut self, theme: &Theme, cx: &mut Context<Self>) -> AnyElement {
        let chip = crate::components::SummaryChip::neutral("Built in \u{b7} read-only");
        self.section("space-manager-instructions", "Space Manager instructions", vec![chip], false, theme, cx, move |_, _| {
            div()
                .id("space-manager-instructions-text")
                .debug_selector(|| "space-manager-instructions-text".into())
                .role(gpui::Role::Group)
                .aria_label(SharedString::from("Built-in Space Manager instructions, read-only"))
                .flex()
                .flex_col()
                .gap(px(2.0))
                .children(mast_proto::space_manager_role_instructions().lines().map(|line| {
                    crate::components::outline_detail_text(line.to_owned(), 12.0, theme.text_muted, theme)
                }))
                .into_any_element()
        })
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

#[cfg(test)]
mod tests {
    use mast_proto::{ChatIndicator, StandingRole, StandingRoleKind, StandingRoleState};

    use super::*;
    use crate::work_outline::store::{fixture_ids::*, fixture_snapshot};

    fn role(kind: StandingRoleKind, scope: &str, chat: &str) -> StandingRole {
        StandingRole {
            id: mast_proto::standing_role_id(kind, scope),
            role: kind,
            scope_item_id: scope.into(),
            current_chat_id: Some(chat.to_owned()),
            chain: vec![chat.to_owned()],
            fallback_chain: Vec::new(),
            state: StandingRoleState::Idle,
            worker_model: None,
            read_only: None,
            disabled_at_ms: None,
        }
    }

    fn chat(id: &str, parent: Option<&str>, title: &str) -> OutlineChat {
        OutlineChat {
            id: id.into(),
            space_id: Some("s".into()),
            parent_chat_id: parent.map(str::to_owned),
            title: title.into(),
            status: ChatIndicator::Idle,
            archived: false,
            stale: false,
            branch: None,
            harness: None,
            pr_number: None,
            visible: true,
            activity: 0,
            tool_failures: None,
            launch_role: None,
        }
    }

    /// The Space Manager at the root, each project's Manager or Coordinator
    /// beneath it and the Leads below; nothing deeper, no Workers, Reviewers
    /// or Verifiers.
    #[test]
    fn the_space_manager_tree_has_the_project_roles_beneath_it() {
        let mut snapshot = fixture_snapshot("s");
        for item in snapshot.items.iter_mut() {
            item.is_project = item.id == LAUNCH || item.id == HOUSEKEEPING;
        }
        let mut space_manager = role(StandingRoleKind::SpaceManager, "s", "c-sm");
        space_manager.read_only = Some(true);
        snapshot.standing_roles = vec![
            space_manager,
            role(StandingRoleKind::Manager, LAUNCH, "c-manager"),
            role(StandingRoleKind::Lead, API, "c-lead"),
            role(StandingRoleKind::Coordinator, API_AUTH, "c-deep"),
            role(StandingRoleKind::Coordinator, HOUSEKEEPING, "c-coord"),
            // Check roles stay in their project's own tree.
            role(StandingRoleKind::Reviewer, API, "c-review"),
            role(StandingRoleKind::Verifier, LAUNCH, "c-verify"),
        ];
        let chats = vec![
            chat("c-sm", None, "Space Manager"),
            chat("c-manager", None, "Launch manager"),
            chat("c-lead", Some("c-manager"), "API lead"),
            chat("c-deep", Some("c-lead"), "Auth coordinator"),
            chat("c-coord", None, "Housekeeping coordinator"),
            chat("c-worker", Some("c-manager"), "Write the parser"),
            chat("c-review", Some("c-lead"), "Check the API"),
            chat("c-verify", Some("c-manager"), "Verify the launch"),
        ];
        let launch_roles = HashMap::from([("c-worker".to_owned(), TreeRole::Worker)]);
        let nodes = space_manager_role_nodes(&snapshot, "s", "Acme", &[], &chats, &launch_roles, Some("c-sm"));
        let shape: Vec<(TreeRole, usize, Option<&str>)> =
            nodes.iter().map(|node| (node.role, node.depth, node.chat_id.as_deref())).collect();
        assert_eq!(
            shape,
            vec![
                (TreeRole::SpaceManager, 0, Some("c-sm")),
                (TreeRole::Manager, 1, Some("c-manager")),
                (TreeRole::Lead, 2, Some("c-lead")),
                (TreeRole::Coordinator, 1, Some("c-coord")),
            ]
        );
        assert_eq!(nodes[0].title, "Acme");
        assert!(nodes[0].is_self && !nodes[1].is_self);

        snapshot.standing_roles.remove(0);
        assert!(space_manager_role_nodes(&snapshot, "s", "Acme", &[], &chats, &launch_roles, None).is_empty());
    }
}
