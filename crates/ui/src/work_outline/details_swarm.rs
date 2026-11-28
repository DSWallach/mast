//! Project Tracker swarm view in Work Item Details (W5-T4).
//!
//! One collapsed "Swarm" section on a project item: active Leads, Living
//! Docs freshness, quota and token burn, and the REQ verification matrix.
//! Everything is built by pure functions from data the panel already holds
//! or reads on expand, so a project nobody opens costs nothing, and the
//! Overview list (`overview/list_rendering.rs`) is not involved at all
//! (Conflict C5): no work is added there when `orchestration_state` is none.
//!
//! Data seams: Lead digests, Living Doc rows and the matrix have no read RPC
//! yet, so the panel feeds them through [`SwarmState`] setters. Quota comes
//! from the existing `GetQuotaHeadroom`.
use gpui::{Context, div, prelude::*, px};
use mast_engine::quota_probes::QuotaHeadroom;
use mast_proto::{
    DocDriftStatus, LeadDigest, LeadDigestStatus, LivingDocRow, StandingRoleKind,
    StandingRoleState, WorkOutlineSnapshot,
};

use super::WorkItemDetails;
use crate::components::{
    outline_detail_row, outline_detail_section, outline_list_heading, outline_secondary_text,
};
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
                state: match (role.state, digest.map(|d| d.status)) {
                    (StandingRoleState::HandingOff, _) => "handing off",
                    (_, Some(LeadDigestStatus::Blocked)) => "blocked",
                    (_, Some(LeadDigestStatus::Done)) => "done",
                    (_, Some(LeadDigestStatus::Unknown)) => "unknown",
                    _ => "in progress",
                },
                summary: digest.map(|d| d.summary.clone()).unwrap_or_default(),
                blockers: digest.map_or(0, |d| d.blockers.len()),
            }
        })
        .collect()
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
    /// Tokens burned, when a source supplies them.
    pub tokens: Option<u64>,
}

pub(crate) fn quota_rows(headroom: &QuotaHeadroom, tokens: &[(String, u64)]) -> Vec<QuotaRow> {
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
                tokens: tokens.iter().find(|(h, _)| *h == provider.harness).map(|(_, n)| *n),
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

/// What the Swarm section holds. Loaded only once the section is opened.
#[derive(Default)]
pub(crate) struct SwarmState {
    pub open: bool,
    pub digests: Vec<LeadDigest>,
    pub docs: Vec<LivingDocRow>,
    pub headroom: Option<QuotaHeadroom>,
    pub headroom_loading: bool,
    pub tokens: Vec<(String, u64)>,
    /// `None` until a matrix is available (W5-T2).
    pub matrix: Option<Vec<MatrixRow>>,
}

fn percent(fraction: f32) -> String {
    format!("{:.0}%", (fraction * 100.0).clamp(0.0, 100.0))
}

fn compact_tokens(n: u64) -> String {
    match n {
        0..=999 => n.to_string(),
        1_000..=999_999 => format!("{:.1}k", n as f64 / 1_000.0),
        _ => format!("{:.1}M", n as f64 / 1_000_000.0),
    }
}

impl WorkItemDetails {
    /// Open or close the Swarm section; the first open asks for quota.
    pub(super) fn toggle_swarm(&mut self, cx: &mut Context<Self>) {
        self.swarm.open = !self.swarm.open;
        if self.swarm.open {
            self.load_swarm_headroom(cx);
            self.load_swarm_docs(cx);
            self.load_swarm_matrix(cx);
        }
        cx.notify();
    }

    /// Read the project's pinned plan and take its REQ matrix. A project with
    /// no pinned plan, or a plan without `requirements`, has no matrix.
    fn load_swarm_matrix(&mut self, cx: &mut Context<Self>) {
        let Some(artifact_id) = self.pinned_plan_id(&self.item_id, cx) else {
            self.swarm.matrix = None;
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
        let project = self.item_id.clone();
        cx.spawn(async move |this, cx| {
            let reply = call.await;
            this.update(cx, |this, cx| {
                if this.item_id == project {
                    this.swarm.matrix = reply.ok().and_then(|reply| matrix_rows(&reply.content));
                }
                cx.notify();
            })
            .ok();
        })
        .detach();
    }

    /// Read the project's Living Doc rows. An engine without the method
    /// leaves the rows empty.
    fn load_swarm_docs(&mut self, cx: &mut Context<Self>) {
        let Some(engine) = self.state.read(cx).engine().cloned() else {
            return;
        };
        let params = serde_json::json!({"spaceId": self.space_id, "projectId": self.item_id});
        let project = self.item_id.clone();
        cx.spawn(async move |this, cx| {
            let result = engine.client().call(mast_rpc::methods::GET_LIVING_DOCS, params).await;
            this.update(cx, |this, cx| {
                if this.item_id == project
                    && let Ok(reply) = result
                    && let Some(rows) = reply.get("rows").cloned().and_then(|rows| serde_json::from_value(rows).ok())
                {
                    this.swarm.docs = rows;
                }
                cx.notify();
            })
            .ok();
        })
        .detach();
    }

    fn load_swarm_headroom(&mut self, cx: &mut Context<Self>) {
        if self.swarm.headroom_loading {
            return;
        }
        let Some(engine) = self.state.read(cx).engine().cloned() else {
            return;
        };
        self.swarm.headroom_loading = true;
        let params = serde_json::json!({"spaceId": self.space_id});
        cx.spawn(async move |this, cx| {
            let result = engine
                .client()
                .call(mast_rpc::methods::GET_QUOTA_HEADROOM, params)
                .await;
            this.update(cx, |this, cx| {
                this.swarm.headroom_loading = false;
                // An engine without the method leaves the section without quota.
                this.swarm.headroom = result.ok().and_then(|v| serde_json::from_value(v).ok());
                cx.notify();
            })
            .ok();
        })
        .detach();
    }

    /// The Swarm section of a project item; `None` for anything else, so a
    /// plain item does no work here.
    pub(super) fn render_swarm_section(
        &self,
        snapshot: &WorkOutlineSnapshot,
        theme: &Theme,
        cx: &mut Context<Self>,
    ) -> Option<gpui::Div> {
        if !self.item()?.is_project {
            return None;
        }
        let open = self.swarm.open;
        let mut section = outline_detail_section(theme).child(
            outline_detail_row(theme)
                .child(outline_list_heading("Swarm".into(), theme))
                .child(
                    crate::work_outline::hints::details_button(
                        "swarm-toggle",
                        if open { "Hide" } else { "Show" },
                        theme,
                    )
                    .debug_selector(|| "swarm-toggle".into())
                    .on_click(cx.listener(|this, _, _, cx| this.toggle_swarm(cx))),
                ),
        );
        if !open {
            return Some(section);
        }
        let heading = |text: &str| outline_secondary_text(text.to_owned(), theme).text_color(theme.text);
        let line = |text: String| div().pl(px(8.0)).child(outline_secondary_text(text, theme));

        let leads = lead_rows(snapshot, &self.item_id, &self.swarm.digests);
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

        let docs = doc_freshness(&self.swarm.docs);
        section = section.child(heading("Living Docs"));
        section = section.child(line(format!(
            "{} fresh, {} owed update, {} drift detected{}",
            docs.fresh,
            docs.owed,
            docs.drift,
            if docs.review > 0 { format!(", {} pending review", docs.review) } else { String::new() },
        )));
        for (doc_id, label) in docs.attention.iter().take(8) {
            section = section.child(line(format!("{label}: {doc_id}")));
        }

        section = section.child(heading("Quota and token burn"));
        match &self.swarm.headroom {
            None => {
                section = section.child(line(if self.swarm.headroom_loading { "Reading quota\u{2026}".into() } else { "Quota unavailable.".into() }));
            }
            Some(headroom) => {
                for row in quota_rows(headroom, &self.swarm.tokens) {
                    let text = if row.needs_sign_in {
                        format!("{}: sign in to read usage", row.provider)
                    } else if row.pending {
                        format!("{}: reading\u{2026}", row.provider)
                    } else if row.window.is_empty() {
                        format!("{}: usage unavailable", row.provider)
                    } else {
                        let burn = row.tokens.map(|n| format!(", {} tokens", compact_tokens(n))).unwrap_or_default();
                        format!("{}: {} of {}{burn}", row.provider, percent(row.used), row.window)
                    };
                    section = section.child(line(text));
                }
            }
        }

        match &self.swarm.matrix {
            None => {
                section = section
                    .child(heading("Verification matrix"))
                    .child(line("This project's pinned plan has no requirements matrix.".into()));
            }
            Some(rows) => {
                section = section.child(heading(&format!("Verification matrix ({} requirements)", rows.len())));
                for row in rows {
                    section = section.child(line(format!(
                        "{}: {} \u{2014} {} ticket(s), {} command(s), {} doc(s)",
                        row.req_id, row.text, row.tickets, row.commands, row.docs
                    )));
                }
            }
        }
        Some(section)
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
        };
        let doc = |id: &str, status| LivingDocRow { doc_id: id.into(), drift_status: status, ..LivingDocRow::default() };
        self.swarm = SwarmState {
            open: true,
            digests: vec![LeadDigest {
                lead_item_id: crate::work_outline::store::fixture_ids::UI.into(),
                status: LeadDigestStatus::Blocked,
                summary: "Waiting on the preview theme tokens".into(),
                blockers: vec!["theme tokens".into()],
                ..LeadDigest::default()
            }],
            docs: vec![
                doc("repo:docs/guide/work-outline.md", DocDriftStatus::OwedUpdate),
                doc("repo:ARCHITECTURE.md", DocDriftStatus::Fresh),
                doc("repo:docs/mcp.md", DocDriftStatus::DriftDetected),
                doc("repo:README.md", DocDriftStatus::Fresh),
            ],
            headroom: Some(QuotaHeadroom {
                providers: vec![
                    ProviderHeadroom { harness: "claude-code".into(), windows: vec![window("5h", 0.41), window("Week", 0.63)], ..Default::default() },
                    ProviderHeadroom { harness: "codex".into(), windows: vec![window("Week", 0.78)], ..Default::default() },
                    ProviderHeadroom { harness: "antigravity".into(), estimated: Some(0.22), ..Default::default() },
                ],
            }),
            headroom_loading: false,
            tokens: vec![("claude-code".into(), 4_820_000), ("codex".into(), 1_310_000)],
            matrix: Some(vec![
                MatrixRow { req_id: "REQ-1".into(), text: "Leads show in the Tracker".into(), tickets: 2, commands: 1, docs: 1 },
                MatrixRow { req_id: "REQ-2".into(), text: "Docs show their freshness".into(), tickets: 1, commands: 1, docs: 1 },
                MatrixRow { req_id: "REQ-3".into(), text: "Quota and burn roll up".into(), tickets: 1, commands: 2, docs: 1 },
            ]),
        };
        cx.notify();
    }
}
