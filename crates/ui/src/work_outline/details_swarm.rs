//! Project Tracker swarm view in Work Item Details (W5-T4).
//!
//! One collapsed "Swarm" section on a project item: active Leads, Living
//! Docs freshness, quota, and the REQ verification matrix.
//! Everything is built by pure functions from data the panel already holds
//! or reads on expand, so a project nobody opens costs nothing, and the
//! Overview list (`overview/list_rendering.rs`) is not involved at all
//! (Conflict C5): no work is added there when `orchestration_state` is none.
//!
//! Sources: Leads come from the snapshot's standing roles, Living Docs from
//! `GetLivingDocs` (asked of the project's owner device), quota from
//! `GetQuotaHeadroom`, and the matrix from the pinned plan's `requirements`.
//! Lead digests and token burn have no source yet; the section says so.
use gpui::{AnyElement, Context, div, prelude::*, px};
use mast_engine::quota_probes::QuotaHeadroom;
use mast_proto::{
    DocDriftStatus, LeadDigest, LeadDigestStatus, LivingDocRow, StandingRoleKind,
    StandingRoleState, WorkOutlineSnapshot,
};

use super::WorkItemDetails;
use crate::components::{outline_detail_section, outline_secondary_text, SummaryChip};
use crate::theme::Theme;

/// One active Lead: the item it leads, its state and its last digest.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct LeadRow {
    pub item_title: String,
    pub chat_id: Option<String>,
    pub state: &'static str,
    pub summary: String,
    pub blockers: usize,
}

/// Leads scoped to `project_id` or any item below it. A role with no chat is
/// a placeholder, not active.
pub(crate) fn lead_rows(
    snapshot: &WorkOutlineSnapshot,
    project_id: &str,
    digests: &[LeadDigest],
) -> Vec<LeadRow> {
    snapshot
        .standing_roles
        .iter()
        .filter(|role| role.role == StandingRoleKind::Lead)
        .filter(|role| role.current_chat_id.is_some())
        .filter(|role| is_within(snapshot, &role.scope_item_id, project_id))
        .map(|role| {
            let digest = digests.iter().find(|d| d.lead_item_id == role.scope_item_id);
            LeadRow {
                item_title: snapshot
                    .item(&role.scope_item_id)
                    .map(|item| item.title.clone())
                    .unwrap_or_else(|| role.scope_item_id.clone()),
                chat_id: role.current_chat_id.clone(),
                state: role_state_label(role.state, digest),
                summary: digest.map(|d| d.summary.clone()).unwrap_or_default(),
                blockers: digest.map_or(0, |d| d.blockers.len()),
            }
        })
        .collect()
}

/// A role's state as the Swarm section and the role tree word it.
pub(crate) fn role_state_label(state: StandingRoleState, digest: Option<&LeadDigest>) -> &'static str {
    match (state, digest.map(|d| d.status)) {
        (StandingRoleState::HandingOff, _) => "handing off",
        (_, Some(LeadDigestStatus::Blocked)) => "blocked",
        (_, Some(LeadDigestStatus::Done)) => "done",
        (_, Some(LeadDigestStatus::Unknown)) => "unknown",
        _ => "in progress",
    }
}

/// One row of the role tree: a role, the item it is scoped to, its state and
/// last digest. `depth` counts the role-bearing levels above it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct RoleTreeRow {
    pub depth: usize,
    pub kind: StandingRoleKind,
    pub item_title: String,
    pub chat_id: Option<String>,
    pub state: &'static str,
    pub summary: String,
    pub blockers: usize,
}

/// The roles around `item_id`, project role first: the roles of its ancestors
/// (top-down), then the roles scoped to the item or anything below it. Each
/// level that holds a role indents its roles' children one step; an item with
/// no role adds no level, so the tree reads project role > item roles >
/// sub-roles. A role with no chat yet still shows (as a placeholder).
pub(crate) fn role_tree_rows(
    snapshot: &WorkOutlineSnapshot,
    item_id: &str,
    digests: &[LeadDigest],
) -> Vec<RoleTreeRow> {
    let mut ancestors = Vec::new();
    let mut current = snapshot.item(item_id).and_then(|item| item.parent_work_item_id.clone());
    for _ in 0..64 {
        let Some(id) = current else { break };
        current = snapshot.item(&id).and_then(|item| item.parent_work_item_id.clone());
        ancestors.push(id);
    }
    ancestors.reverse();
    let mut rows = Vec::new();
    let mut depth = 0;
    for id in &ancestors {
        if push_roles_of(snapshot, id, depth, digests, &mut rows) {
            depth += 1;
        }
    }
    walk_roles(snapshot, item_id, depth, digests, &mut rows, 0);
    rows
}

fn walk_roles(
    snapshot: &WorkOutlineSnapshot,
    item_id: &str,
    depth: usize,
    digests: &[LeadDigest],
    rows: &mut Vec<RoleTreeRow>,
    guard: usize,
) {
    if guard > 64 {
        return;
    }
    let next = depth + usize::from(push_roles_of(snapshot, item_id, depth, digests, rows));
    if let Some(item) = snapshot.item(item_id) {
        for child in &item.child_ids {
            walk_roles(snapshot, child, next, digests, rows, guard + 1);
        }
    }
}

/// Append the roles scoped to `item_id`; whether there were any.
fn push_roles_of(
    snapshot: &WorkOutlineSnapshot,
    item_id: &str,
    depth: usize,
    digests: &[LeadDigest],
    rows: &mut Vec<RoleTreeRow>,
) -> bool {
    let mut roles: Vec<_> = snapshot.standing_roles.iter().filter(|role| role.scope_item_id == item_id).collect();
    roles.sort_by_key(|role| match role.role {
        StandingRoleKind::Manager => 0,
        StandingRoleKind::Assistant => 1,
        StandingRoleKind::Lead => 2,
        StandingRoleKind::Coordinator => 3,
        StandingRoleKind::SpaceManager => 4,
        StandingRoleKind::Reviewer => 5,
        StandingRoleKind::Verifier => 6,
    });
    for role in &roles {
        // A digest is a Lead's report; Managers and Assistants have none.
        let digest = (role.role == StandingRoleKind::Lead)
            .then(|| digests.iter().find(|d| d.lead_item_id == role.scope_item_id))
            .flatten();
        rows.push(RoleTreeRow {
            depth,
            kind: role.role,
            item_title: snapshot.item(item_id).map(|item| item.title.clone()).unwrap_or_else(|| item_id.to_owned()),
            chat_id: role.current_chat_id.clone(),
            state: role_state_label(role.state, digest),
            summary: digest.map(|d| d.summary.clone()).unwrap_or_default(),
            blockers: digest.map_or(0, |d| d.blockers.len()),
        });
    }
    !roles.is_empty()
}

/// The accent a role's rows carry: a strip on the edge, never a tint. It is
/// the role's Role colours entry, so it matches the role's Outline row.
pub(crate) fn role_accent(kind: StandingRoleKind, theme: &Theme) -> gpui::Hsla {
    use mast_theme::RoleColorKey;
    match kind {
        StandingRoleKind::Manager => theme.role_strip(RoleColorKey::ProjectManager),
        StandingRoleKind::Lead => theme.role_strip(RoleColorKey::Lead),
        StandingRoleKind::Coordinator => theme.role_strip(RoleColorKey::Coordinator),
        StandingRoleKind::Assistant => theme.text_muted,
        StandingRoleKind::SpaceManager => theme.role_strip(RoleColorKey::SpaceManager),
        StandingRoleKind::Reviewer => theme.role_strip(RoleColorKey::Reviewer),
        StandingRoleKind::Verifier => theme.role_strip(RoleColorKey::Verifier),
    }
}

/// Whether `item_id` is `ancestor_id` or one of its descendants. Bounded so a
/// corrupt parent cycle cannot loop.
fn is_within(snapshot: &WorkOutlineSnapshot, item_id: &str, ancestor_id: &str) -> bool {
    let mut current = Some(item_id.to_owned());
    for _ in 0..64 {
        let Some(id) = current else { return false };
        if id == ancestor_id {
            return true;
        }
        current = snapshot.item(&id).and_then(|item| item.parent_work_item_id.clone());
    }
    false
}

/// Counts of Living Docs by freshness, plus the rows that need attention.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(crate) struct DocFreshness {
    pub fresh: usize,
    pub owed: usize,
    pub drift: usize,
    pub review: usize,
    /// Doc id and label of each non-fresh doc.
    pub attention: Vec<(String, &'static str)>,
}

pub(crate) fn doc_status_label(status: DocDriftStatus) -> &'static str {
    match status {
        DocDriftStatus::Fresh => "Fresh",
        DocDriftStatus::OwedUpdate => "Owed update",
        DocDriftStatus::DriftDetected => "Drift detected",
        DocDriftStatus::PendingReview => "Pending review",
    }
}

pub(crate) fn doc_freshness(rows: &[LivingDocRow]) -> DocFreshness {
    let mut out = DocFreshness::default();
    for row in rows {
        match row.drift_status {
            DocDriftStatus::Fresh => out.fresh += 1,
            DocDriftStatus::OwedUpdate => out.owed += 1,
            DocDriftStatus::DriftDetected => out.drift += 1,
            DocDriftStatus::PendingReview => out.review += 1,
        }
        if row.drift_status != DocDriftStatus::Fresh {
            out.attention
                .push((row.doc_id.clone(), doc_status_label(row.drift_status)));
        }
    }
    out
}

/// One provider's quota line: its fullest window.
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct QuotaRow {
    pub provider: String,
    pub window: String,
    /// 0.0..=1.0 of the fullest window.
    pub used: f32,
    pub needs_sign_in: bool,
    pub pending: bool,
}

pub(crate) fn quota_rows(headroom: &QuotaHeadroom) -> Vec<QuotaRow> {
    headroom
        .providers
        .iter()
        .map(|provider| {
            let fullest = provider
                .windows
                .iter()
                .map(|w| (w.label.as_str(), w.used_fraction.max(w.credit_budget_fraction.unwrap_or(0.0))))
                .max_by(|a, b| a.1.total_cmp(&b.1));
            let (window, used) = match (fullest, provider.estimated) {
                (Some((label, used)), _) => (label.to_owned(), used),
                (None, Some(estimate)) => ("Estimated".to_owned(), estimate),
                (None, None) => (String::new(), 0.0),
            };
            QuotaRow {
                provider: provider.harness.clone(),
                window,
                used: used.clamp(0.0, 1.0),
                needs_sign_in: provider.needs_sign_in,
                pending: provider.pending,
            }
        })
        .collect()
}

/// One REQ row of the plan's spec traceability matrix: what maps to it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct MatrixRow {
    pub req_id: String,
    pub text: String,
    pub tickets: usize,
    pub commands: usize,
    pub docs: usize,
}

/// The matrix of a plan's source. `None` for a plan that does not parse or
/// has no `requirements` (the matrix is opt-in).
pub(crate) fn matrix_rows(plan_source: &str) -> Option<Vec<MatrixRow>> {
    let plan = mast_proto::plan::Plan::parse(plan_source).ok()?;
    Some(
        plan.requirements?
            .into_iter()
            .map(|req| MatrixRow {
                req_id: req.id,
                text: req.text,
                tickets: req.tickets.len(),
                commands: req.acceptance_commands.len(),
                docs: req.doc_requirements.len(),
            })
            .collect(),
    )
}

/// Where a read of the Swarm section stands. A read that has not answered is
/// never shown as an empty result.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub(crate) enum Load<T> {
    /// Not asked for: the section has not been opened.
    #[default]
    Idle,
    Loading,
    Ready(T),
    Failed,
}

/// The REQ matrix of the project's pinned plan.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub(crate) enum MatrixState {
    #[default]
    Idle,
    Loading,
    NoPinnedPlan,
    /// The plan has no `requirements` (the matrix is opt-in), or does not parse.
    NoRequirements,
    Unavailable,
    Ready(Vec<MatrixRow>),
}

/// What the Swarm section holds. Nothing is read until the section is opened.
#[derive(Default)]
pub(crate) struct SwarmState {
    /// The reads of the current open have been started; cleared when the
    /// section closes so the next open reads again.
    pub started: bool,
    /// Lead digests are not stored yet, so this stays empty; the Lead rows
    /// take their state from the standing roles alone.
    pub digests: Vec<LeadDigest>,
    pub docs: Load<Vec<LivingDocRow>>,
    pub headroom: Load<QuotaHeadroom>,
    pub matrix: MatrixState,
}

fn percent(fraction: f32) -> String {
    format!("{:.0}%", (fraction * 100.0).clamp(0.0, 100.0))
}

/// The line for the Living Docs counts, or the reason there are none.
pub(crate) fn docs_lines(docs: &Load<Vec<LivingDocRow>>) -> Vec<String> {
    match docs {
        Load::Idle | Load::Loading => vec!["Reading Living Docs\u{2026}".into()],
        Load::Failed => vec!["Living Docs unavailable.".into()],
        Load::Ready(rows) if rows.is_empty() => vec!["No Living Docs recorded.".into()],
        Load::Ready(rows) => {
            let docs = doc_freshness(rows);
            let mut lines = vec![format!(
                "{} fresh, {} owed update, {} drift detected{}",
                docs.fresh,
                docs.owed,
                docs.drift,
                if docs.review > 0 { format!(", {} pending review", docs.review) } else { String::new() },
            )];
            lines.extend(docs.attention.iter().take(8).map(|(doc_id, label)| format!("{label}: {doc_id}")));
            lines
        }
    }
}

/// The heading and lines of the matrix block.
pub(crate) fn matrix_lines(matrix: &MatrixState) -> (String, Vec<String>) {
    let heading = "Verification matrix".to_owned();
    match matrix {
        MatrixState::Idle | MatrixState::Loading => (heading, vec!["Reading the pinned plan\u{2026}".into()]),
        MatrixState::NoPinnedPlan => (heading, vec!["No pinned plan.".into()]),
        MatrixState::NoRequirements => (heading, vec!["The pinned plan has no requirements matrix.".into()]),
        MatrixState::Unavailable => (heading, vec!["Pinned plan unavailable.".into()]),
        MatrixState::Ready(rows) => (
            format!("{heading} ({} requirements)", rows.len()),
            rows.iter()
                .map(|row| {
                    format!(
                        "{}: {} \u{2014} {} ticket(s), {} command(s), {} doc(s)",
                        row.req_id, row.text, row.tickets, row.commands, row.docs
                    )
                })
                .collect(),
        ),
    }
}

/// Parameters for `GET_LIVING_DOCS`. `targetDeviceId` names the device that
/// owns the project so a remote project is read there; it is null (read
/// locally) when the owner is unknown or empty.
pub(super) fn living_docs_params(
    space_id: &str,
    project_id: &str,
    owner_device_id: Option<&str>,
) -> serde_json::Value {
    let owner = owner_device_id.filter(|id| !id.is_empty());
    serde_json::json!({"spaceId": space_id, "projectId": project_id, "targetDeviceId": owner})
}

impl WorkItemDetails {
    /// Follow the Swarm section's open state. Opening reads quota, the
    /// project's Living Docs and its pinned plan again; a closed section reads
    /// nothing.
    pub(super) fn sync_swarm_reads(&mut self, open: bool, cx: &mut Context<Self>) {
        if !open {
            self.swarm.started = false;
        } else if !self.swarm.started {
            self.swarm.started = true;
            self.load_swarm_headroom(cx);
            self.load_swarm_docs(cx);
            self.load_swarm_matrix(cx);
        }
    }

    /// Read the project's pinned plan and take its REQ matrix.
    fn load_swarm_matrix(&mut self, cx: &mut Context<Self>) {
        let Some(artifact_id) = self.pinned_plan_id(&self.item_id, cx) else {
            self.swarm.matrix = MatrixState::NoPinnedPlan;
            return;
        };
        let target_device_id = self
            .artifact_params(&artifact_id, cx)
            .and_then(|(local, device)| (!local).then_some(device));
        let call = self.state.read(cx).artifact_actions().content(mast_proto::ArtifactContentParams {
            artifact_id,
            revision: None,
            companion: None,
            target_device_id,
        });
        self.swarm.matrix = MatrixState::Loading;
        let project = self.item_id.clone();
        cx.spawn(async move |this, cx| {
            let reply = call.await;
            this.update(cx, |this, cx| {
                if this.item_id == project {
                    this.swarm.matrix = match reply {
                        Err(_) => MatrixState::Unavailable,
                        Ok(reply) => match matrix_rows(&reply.content) {
                            Some(rows) => MatrixState::Ready(rows),
                            None => MatrixState::NoRequirements,
                        },
                    };
                }
                cx.notify();
            })
            .ok();
        })
        .detach();
    }

    /// Read the project's Living Doc rows from the device that owns the
    /// project, as the documentation inventory does. An engine that cannot
    /// answer shows "unavailable", never an empty ledger.
    fn load_swarm_docs(&mut self, cx: &mut Context<Self>) {
        let Some(engine) = self.state.read(cx).engine().cloned() else {
            self.swarm.docs = Load::Failed;
            return;
        };
        let owner = self
            .snapshot
            .as_ref()
            .and_then(|snapshot| snapshot.execution_space.as_ref())
            .map(|space| space.device_id.as_str());
        let params = living_docs_params(&self.space_id, &self.item_id, owner);
        self.swarm.docs = Load::Loading;
        let project = self.item_id.clone();
        cx.spawn(async move |this, cx| {
            let result = engine.client().call(mast_rpc::methods::GET_LIVING_DOCS, params).await;
            this.update(cx, |this, cx| {
                if this.item_id == project {
                    this.swarm.docs = result
                        .ok()
                        .and_then(|reply| reply.get("rows").cloned())
                        .and_then(|rows| serde_json::from_value(rows).ok())
                        .map_or(Load::Failed, Load::Ready);
                }
                cx.notify();
            })
            .ok();
        })
        .detach();
    }

    fn load_swarm_headroom(&mut self, cx: &mut Context<Self>) {
        if self.swarm.headroom == Load::Loading {
            return;
        }
        let Some(engine) = self.state.read(cx).engine().cloned() else {
            self.swarm.headroom = Load::Failed;
            return;
        };
        self.swarm.headroom = Load::Loading;
        let params = serde_json::json!({"spaceId": self.space_id});
        cx.spawn(async move |this, cx| {
            let result = engine
                .client()
                .call(mast_rpc::methods::GET_QUOTA_HEADROOM, params)
                .await;
            this.update(cx, |this, cx| {
                this.swarm.headroom = result
                    .ok()
                    .and_then(|v| serde_json::from_value(v).ok())
                    .map_or(Load::Failed, Load::Ready);
                cx.notify();
            })
            .ok();
        })
        .detach();
    }

    /// The role tree: one row per role, indented by level, each with an accent
    /// strip for its kind, its state, last digest and blockers. A row with a
    /// chat opens it. `None` when nothing holds a role around the item.
    pub(super) fn render_role_tree(&mut self, snapshot: &WorkOutlineSnapshot, theme: &Theme, cx: &mut Context<Self>) -> Option<AnyElement> {
        let rows = role_tree_rows(snapshot, &self.item_id, &self.swarm.digests);
        if rows.is_empty() {
            return None;
        }
        let mut tree = outline_detail_section(theme).debug_selector(|| "details-role-tree".into());
        for (ix, row) in rows.into_iter().enumerate() {
            let accent = role_accent(row.kind, theme);
            let label = match row.kind {
                StandingRoleKind::Manager => "Manager",
                StandingRoleKind::Assistant => "Assistant",
                StandingRoleKind::Lead => "Lead",
                StandingRoleKind::Coordinator => "Coordinator",
                StandingRoleKind::SpaceManager => "Space Manager",
                StandingRoleKind::Reviewer => "Reviewer",
                StandingRoleKind::Verifier => "Verifier",
            };
            let chat = row.chat_id.clone();
            let mut line = div()
                .id(("details-role-row", ix))
                .debug_selector(move || format!("details-role-row-{ix}"))
                .flex()
                .flex_row()
                .items_stretch()
                .gap(px(6.0))
                .ml(px(12.0 * row.depth as f32))
                .when(chat.is_some(), |el| el.cursor_pointer().hover(|el| el.bg(theme.element_hover)))
                .child(div().flex_none().w(px(2.0)).bg(accent))
                .child(
                    div()
                        .flex_1()
                        .min_w_0()
                        .flex()
                        .flex_col()
                        .child(
                            div()
                                .flex()
                                .flex_row()
                                .gap(px(6.0))
                                .child(outline_secondary_text(label.to_owned(), theme).text_color(theme.text))
                                .child(outline_secondary_text(row.item_title.clone(), theme))
                                .child(outline_secondary_text(row.state.to_owned(), theme).text_color(if row.state == "blocked" { theme.warning } else { theme.text_faint })),
                        )
                        .when(row.blockers > 0, |el| {
                            el.child(outline_secondary_text(format!("{} blocker(s)", row.blockers), theme).text_color(theme.warning))
                        })
                        .when(!row.summary.is_empty(), |el| {
                            el.child(outline_secondary_text(row.summary.lines().next().unwrap_or("").to_owned(), theme))
                        }),
                );
            if let Some(chat) = chat {
                line = line.on_click(cx.listener(move |_, _, _, cx| cx.emit(super::DetailsEvent::OpenChat(chat.clone()))));
            }
            tree = tree.child(line);
        }
        Some(tree.into_any_element())
    }

    /// The Swarm section of a project item; `None` for anything else, so a
    /// plain item does no work here.
    pub(super) fn render_swarm_section(
        &mut self,
        snapshot: &WorkOutlineSnapshot,
        theme: &Theme,
        cx: &mut Context<Self>,
    ) -> Option<AnyElement> {
        if !self.item()?.is_project {
            return None;
        }
        let open = self.section_open("swarm", false, cx);
        self.sync_swarm_reads(open, cx);
        let summary = if matches!(self.swarm.docs, Load::Idle) {
            Vec::new()
        } else {
            let workers = lead_rows(snapshot, &self.item_id, &self.swarm.digests).len();
            vec![SummaryChip::neutral(format!("{workers} worker{}", if workers == 1 { "" } else { "s" }))]
        };
        Some(self.section("swarm", "Swarm", summary, false, theme, cx, |this, _| {
            let mut section = outline_detail_section(theme);
            let heading = |text: &str| outline_secondary_text(text.to_owned(), theme).text_color(theme.text);
            let line = |text: String| div().pl(px(8.0)).child(outline_secondary_text(text, theme));

            let leads = lead_rows(snapshot, &this.item_id, &this.swarm.digests);
            section = section.child(heading(&format!("Active Leads ({})", leads.len())));
            if leads.is_empty() {
                section = section.child(line("No Leads running.".into()));
            }
            for lead in &leads {
                let mut text = format!("{} \u{2014} {}", lead.item_title, lead.state);
                if lead.blockers > 0 {
                    text.push_str(&format!(", {} blocker(s)", lead.blockers));
                }
                if !lead.summary.is_empty() {
                    text.push_str(&format!(": {}", lead.summary.lines().next().unwrap_or("")));
                }
                section = section.child(line(text));
            }
            section = section.child(line("Lead digests: not available yet.".into()));

            section = section.child(heading("Living Docs"));
            for text in docs_lines(&this.swarm.docs) {
                section = section.child(line(text));
            }

            section = section.child(heading("Quota and token burn"));
            match &this.swarm.headroom {
                Load::Idle | Load::Loading => section = section.child(line("Reading quota\u{2026}".into())),
                Load::Failed => section = section.child(line("Quota unavailable.".into())),
                Load::Ready(headroom) => {
                    for row in quota_rows(headroom) {
                        let text = if row.needs_sign_in {
                            format!("{}: sign in to read usage", row.provider)
                        } else if row.pending {
                            format!("{}: reading\u{2026}", row.provider)
                        } else if row.window.is_empty() {
                            format!("{}: usage unavailable", row.provider)
                        } else {
                            format!("{}: {} of {}", row.provider, percent(row.used), row.window)
                        };
                        section = section.child(line(text));
                    }
                }
            }
            section = section.child(line("Token burn: not available yet.".into()));

            let (matrix_heading, matrix_body) = matrix_lines(&this.swarm.matrix);
            section = section.child(heading(&matrix_heading));
            for text in matrix_body {
                section = section.child(line(text));
            }
            section.into_any_element()
        }))
    }
}

#[cfg(test)]
#[path = "details_swarm_tests.rs"]
mod tests;

/// Preview fixture data: `launch` becomes a project whose API and UI items
/// each have a Lead.
#[cfg(feature = "snapshot")]
pub(crate) fn preview_snapshot(mut snapshot: WorkOutlineSnapshot) -> WorkOutlineSnapshot {
    use crate::work_outline::store::fixture_ids::{API, LAUNCH, UI};
    if let Some(item) = snapshot.items.iter_mut().find(|item| item.id == LAUNCH) {
        item.is_project = true;
    }
    let lead = |scope: &str, chat: &str| mast_proto::StandingRole {
        id: mast_proto::standing_role_id(StandingRoleKind::Lead, scope),
        role: StandingRoleKind::Lead,
        scope_item_id: scope.into(),
        current_chat_id: Some(chat.into()),
        chain: vec![chat.into()],
        fallback_chain: Vec::new(),
        state: StandingRoleState::Idle,
        worker_model: None,
        read_only: None,
        disabled_at_ms: None,
    };
    snapshot.standing_roles = vec![lead(API, "lead-api"), lead(UI, "lead-ui")];
    snapshot
}

#[cfg(feature = "snapshot")]
impl WorkItemDetails {
    /// Open the Swarm section with fixed data, so the preview needs no engine.
    pub(crate) fn set_preview_swarm(&mut self, cx: &mut Context<Self>) {
        use mast_engine::quota_probes::ProviderHeadroom;
        use mast_proto::{ScopedUsageWindow, UsageWindowScope};
        let window = |label: &str, used| ScopedUsageWindow {
            label: label.into(),
            used_fraction: used,
            resets_at: None,
            scope: UsageWindowScope::AccountWide,
            credit_budget_fraction: None,
            models: Vec::new(),
        };
        let doc = |id: &str, status| LivingDocRow { doc_id: id.into(), drift_status: status, ..LivingDocRow::default() };
        let dir = self.state.read(cx).data_dir.clone();
        self.sections.ensure_loaded(dir.as_deref());
        self.sections.reveal(crate::work_outline::section_state::DetailKind::Project, "swarm");
        self.swarm = SwarmState {
            started: true,
            digests: Vec::new(),
            docs: Load::Ready(vec![
                doc("repo:docs/guide/work-outline.md", DocDriftStatus::OwedUpdate),
                doc("repo:ARCHITECTURE.md", DocDriftStatus::Fresh),
                doc("repo:docs/mcp.md", DocDriftStatus::DriftDetected),
                doc("repo:README.md", DocDriftStatus::Fresh),
            ]),
            headroom: Load::Ready(QuotaHeadroom {
                providers: vec![
                    ProviderHeadroom { harness: "claude-code".into(), windows: vec![window("5h", 0.41), window("Week", 0.63)], ..Default::default() },
                    ProviderHeadroom { harness: "codex".into(), windows: vec![window("Week", 0.78)], ..Default::default() },
                    ProviderHeadroom { harness: "antigravity".into(), estimated: Some(0.22), ..Default::default() },
                ],
            }),
            matrix: MatrixState::Ready(vec![
                MatrixRow { req_id: "REQ-1".into(), text: "Leads show in the Tracker".into(), tickets: 2, commands: 1, docs: 1 },
                MatrixRow { req_id: "REQ-2".into(), text: "Docs show their freshness".into(), tickets: 1, commands: 1, docs: 1 },
                MatrixRow { req_id: "REQ-3".into(), text: "Quota rolls up".into(), tickets: 1, commands: 2, docs: 1 },
            ]),
        };
        cx.notify();
    }
}
