//! Space settings → **Context profiles**: shows the compiled `.mast/AGENTS.md`
//! slice per role (with token count, budget, kept/dropped sections, and live
//! diagnostics) and lets the user edit `.mast/AGENTS.md` and
//! `.mast/context.toml` directly on the Space's owning device.

use gpui::{AnyElement, Context, Entity, SharedString, div, prelude::*, px};
use mast_engine::context_profile::{
    self, CompileInputs, CompiledSlice, DropReason, MAX_FILE_BYTES, SectionUse,
};
use mast_engine::context_slice::PacketTier;
use mast_proto::context_profile::{
    Capability, ContextProfile, ContextProfileFileWrite, DiagnosticSeverity, ProfileDiagnostic,
    ProfileRole, SaveSpaceContextProfileParams, SectionVariant, SettingsSource,
    SpaceContextProfileFiles, VariantChoice,
};

use super::WorkItemDetails;
use crate::components::{ButtonSize, ButtonVariant, SummaryChip, SummaryTone};
use crate::composer::ComposerInput;
use crate::theme::Theme;
use mast_proto::WorkOutlineError;

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub(super) enum ProfileFileTab {
    #[default]
    Agents,
    ContextToml,
}

/// Posted when a user Reload's reply lands; its selector only exists after the reply.
const RELOADED_NOTICE: &str = "Reloaded from disk.";

pub(super) struct ContextProfileState {
    /// `(space_id, device_id)` that was last fetched.
    requested_for: Option<(String, Option<String>)>,
    /// Bumped per fetch so late replies for an older Space are ignored.
    fetch_generation: u64,
    /// Bumped per save. Kept apart from `fetch_generation` so a fetch never
    /// strands a running save in `saving`, nor a save a running fetch in `loading`.
    save_generation: u64,
    loading: bool,
    saving: bool,
    files: Option<SpaceContextProfileFiles>,
    error: Option<String>,
    notice: Option<String>,
    /// The in-flight fetch is a user Reload, so its reply posts a notice.
    reload_in_flight: bool,
    selected_role: ProfileRole,
    selected_tier: PacketTier,
    pub(super) editing: bool,
    active_tab: ProfileFileTab,
    pub(super) agents_input: Entity<ComposerInput>,
    pub(super) context_toml_input: Entity<ComposerInput>,
}

impl ContextProfileState {
    pub(super) fn new(
        agents_input: Entity<ComposerInput>,
        context_toml_input: Entity<ComposerInput>,
    ) -> Self {
        Self {
            requested_for: None,
            fetch_generation: 0,
            save_generation: 0,
            loading: false,
            saving: false,
            files: None,
            error: None,
            notice: None,
            reload_in_flight: false,
            selected_role: ProfileRole::Worker,
            selected_tier: PacketTier::Tier2,
            editing: false,
            active_tab: ProfileFileTab::Agents,
            agents_input,
            context_toml_input,
        }
    }
}

/// One role's effective profile and compiled slice for the selected tier.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct RolePreview {
    pub role: ProfileRole,
    pub profile: ContextProfile,
    pub slice: CompiledSlice,
}

/// Compiled view of a Space's context profiles at a given tier.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct PreviewReport {
    pub section_count: usize,
    pub roles: Vec<RolePreview>,
    pub diagnostics: Vec<ProfileDiagnostic>,
}

/// Parse and compile `agents_md` and `context_toml` for every role at `tier`.
pub(crate) fn compile_preview(
    agents_md: &str,
    context_toml: &str,
    load_diagnostics: &[ProfileDiagnostic],
    tier: PacketTier,
) -> PreviewReport {
    let mut diagnostics = load_diagnostics.to_vec();
    let (sections, agent_diags) = context_profile::parse_agents(agents_md);
    diagnostics.extend(agent_diags);
    let (profiles, profile_diags) = context_profile::parse_profiles(context_toml);
    diagnostics.extend(profile_diags);
    let roles = ProfileRole::ALL
        .into_iter()
        .map(|role| {
            let profile = profiles.for_role(role);
            let slice = context_profile::compile(&CompileInputs {
                sections: &sections,
                profile: &profile,
                role,
                tier,
                owned_paths: &[],
                read_slice_available: true,
                headroom_tokens: None,
            });
            RolePreview {
                role,
                profile,
                slice,
            }
        })
        .collect();
    PreviewReport {
        section_count: sections.len(),
        roles,
        diagnostics,
    }
}

/// Header summary chips shown on the Context profiles section.
pub(crate) fn summary_chips(
    files: Option<&SpaceContextProfileFiles>,
    loading: bool,
    report: Option<&PreviewReport>,
) -> Vec<SummaryChip> {
    if loading && files.is_none() {
        return vec![SummaryChip::neutral("loading")];
    }
    let Some(files) = files else {
        return Vec::new();
    };
    if !files.agents_exists && !files.context_toml_exists && files.diagnostics.is_empty() {
        return vec![SummaryChip::neutral("not configured")];
    }
    let Some(report) = report else {
        return Vec::new();
    };
    let mut chips = vec![SummaryChip::neutral(format!(
        "{} {}",
        report.section_count,
        if report.section_count == 1 {
            "section"
        } else {
            "sections"
        }
    ))];
    if let Some(worker) = report.roles.iter().find(|r| r.role == ProfileRole::Worker) {
        let label = format!("{} tok (worker)", worker.slice.tokens);
        let tone = if worker.slice.over_budget {
            SummaryTone::Warning
        } else {
            SummaryTone::Neutral
        };
        chips.push(SummaryChip::new(label, tone));
    }
    let any_other_over = report
        .roles
        .iter()
        .any(|r| r.role != ProfileRole::Worker && r.slice.over_budget);
    if any_other_over {
        chips.push(SummaryChip::new("over budget", SummaryTone::Warning));
    }
    let errors = report
        .diagnostics
        .iter()
        .filter(|d| d.severity == DiagnosticSeverity::Error)
        .count();
    let warnings = report.diagnostics.len().saturating_sub(errors);
    if errors > 0 {
        chips.push(SummaryChip::new(
            format!("{errors} {}", if errors == 1 { "error" } else { "errors" }),
            SummaryTone::Warning,
        ));
    } else if warnings > 0 {
        chips.push(SummaryChip::new(
            format!(
                "{warnings} {}",
                if warnings == 1 { "warning" } else { "warnings" }
            ),
            SummaryTone::Warning,
        ));
    }
    chips
}

pub(crate) fn drop_reason_label(reason: DropReason) -> &'static str {
    match reason {
        DropReason::Role => "other role",
        DropReason::Tier => "other tier",
        DropReason::Paths => "path filter",
        DropReason::Excluded => "excluded",
        DropReason::Variant => "other variant",
        DropReason::LowPriority => "budget (low)",
        DropReason::NormalPriority => "budget (normal)",
    }
}

pub(crate) fn tier_label(tier: PacketTier) -> &'static str {
    match tier {
        PacketTier::Tier1 => "Tier 1",
        PacketTier::Tier2 => "Tier 2",
        PacketTier::Tier3 => "Tier 3",
    }
}

fn capability_name(cap: &Capability) -> String {
    match cap {
        Capability::Shell => "shell".into(),
        Capability::Edit => "edit".into(),
        Capability::Search => "search".into(),
        Capability::Web => "web".into(),
        Capability::Subagents => "subagents".into(),
        Capability::Browser => "browser".into(),
        Capability::Mcp(server) => format!("mcp:{server}"),
        Capability::Unknown(other) => other.clone(),
    }
}

fn settings_source_name(source: SettingsSource) -> &'static str {
    match source {
        SettingsSource::User => "user",
        SettingsSource::Project => "project",
        SettingsSource::Local => "local",
    }
}

/// Concise summary of non-default profile knobs for the selected role.
pub(crate) fn profile_knobs_summary(profile: &ContextProfile) -> Option<String> {
    let mut parts = Vec::new();
    if !profile.deliver {
        parts.push("deliver: off".to_owned());
    }
    if let Some(tier) = profile.tiers {
        parts.push(format!("tier override: {tier}"));
    }
    match profile.variant {
        VariantChoice::Auto => {}
        VariantChoice::Short => parts.push("variant: short".to_owned()),
        VariantChoice::Full => parts.push("variant: full".to_owned()),
    }
    if let Some(caps) = &profile.capabilities {
        let joined = caps
            .iter()
            .map(capability_name)
            .collect::<Vec<_>>()
            .join(", ");
        parts.push(format!("capabilities: [{joined}]"));
    }
    if let Some(servers) = &profile.servers {
        parts.push(format!("servers: [{}]", servers.join(", ")));
    }
    if let Some(sources) = &profile.settings_sources {
        let joined = sources
            .iter()
            .copied()
            .map(settings_source_name)
            .collect::<Vec<_>>()
            .join(", ");
        parts.push(format!("settings: [{joined}]"));
    }
    if let Some(mem) = profile.memory_index {
        parts.push(format!("memory index: {}", if mem { "on" } else { "off" }));
    }
    (!parts.is_empty()).then(|| parts.join(" \u{b7} "))
}

pub(crate) fn starter_agents_md() -> &'static str {
    "# Space Overview\n<!-- mast: roles=worker,verifier,reviewer,coordinator,lead,manager priority=high -->\nCore rules shared across autonomous chats in this Space.\n\n## Verification\n<!-- mast: roles=worker,verifier,reviewer priority=normal -->\nList required checks and build steps here.\n"
}

pub(crate) fn starter_context_toml() -> &'static str {
    "[profile.default]\nbudget_tokens = 1200\n\n[profile.interactive]\ndeliver = false\n\n[profile.title]\ndeliver = false\n"
}

fn format_diagnostic(diag: &ProfileDiagnostic) -> String {
    let severity = match diag.severity {
        DiagnosticSeverity::Error => "error",
        DiagnosticSeverity::Warning => "warning",
    };
    if diag.line > 0 {
        format!("[{severity}] {}:{}: {}", diag.file, diag.line, diag.message)
    } else {
        format!("[{severity}] {}: {}", diag.file, diag.message)
    }
}

fn format_section_use(section: &SectionUse) -> String {
    let variant = match section.variant {
        Some(SectionVariant::Short) => " (short)",
        Some(SectionVariant::Full) => " (full)",
        None => "",
    };
    if section.kept {
        format!("{}{variant} \u{b7} {} B", section.title, section.bytes)
    } else {
        let reason = section.reason.map(drop_reason_label).unwrap_or("omitted");
        format!("{}{variant} \u{b7} {reason}", section.title)
    }
}

impl WorkItemDetails {
    fn context_profile_target(&self, cx: &Context<Self>) -> Option<String> {
        self.state
            .read(cx)
            .space_row(&self.space_id)
            .map(|space| space.device_id.clone())
    }

    pub(super) fn ensure_context_profile(&mut self, cx: &mut Context<Self>) {
        let wanted = (self.space_id.clone(), self.context_profile_target(cx));
        if self.context_profile.requested_for.as_ref() == Some(&wanted) {
            return;
        }
        self.fetch_context_profile(wanted, cx);
    }

    pub(super) fn reload_context_profile(&mut self, cx: &mut Context<Self>) {
        if self.context_profile.saving {
            return;
        }
        let wanted = (self.space_id.clone(), self.context_profile_target(cx));
        self.fetch_context_profile(wanted, cx);
        self.context_profile.reload_in_flight = true;
    }

    fn fetch_context_profile(&mut self, wanted: (String, Option<String>), cx: &mut Context<Self>) {
        self.context_profile.requested_for = Some(wanted.clone());
        self.context_profile.loading = true;
        self.context_profile.error = None;
        self.context_profile.notice = None;
        self.context_profile.reload_in_flight = false;
        self.context_profile.fetch_generation += 1;
        let generation = self.context_profile.fetch_generation;
        let task = self
            .state
            .read(cx)
            .work_outline_actions()
            .get_space_context_profile(&wanted.0, wanted.1);
        cx.spawn(async move |this, cx| {
            let result = task.await;
            this.update(cx, |this, cx| {
                this.apply_fetch_result(generation, result, cx)
            })
            .ok();
        })
        .detach();
        cx.notify();
    }

    fn apply_fetch_result(
        &mut self,
        generation: u64,
        result: Result<SpaceContextProfileFiles, WorkOutlineError>,
        cx: &mut Context<Self>,
    ) {
        if self.context_profile.fetch_generation != generation {
            return;
        }
        self.context_profile.loading = false;
        match result {
            Ok(files) => {
                self.context_profile.files = Some(files);
                self.context_profile.error = None;
                if std::mem::take(&mut self.context_profile.reload_in_flight) {
                    self.context_profile.notice = Some(RELOADED_NOTICE.to_owned());
                }
            }
            Err(error) => {
                self.context_profile.error = Some(error.message);
            }
        }
        self.context_profile.reload_in_flight = false;
        cx.notify();
    }

    fn apply_save_result(
        &mut self,
        generation: u64,
        saved_for: (String, Option<String>),
        saved_label: &str,
        result: Result<SpaceContextProfileFiles, WorkOutlineError>,
        cx: &mut Context<Self>,
    ) {
        if self.context_profile.save_generation != generation {
            return;
        }
        self.context_profile.saving = false;
        if self.context_profile.requested_for.as_ref() != Some(&saved_for) {
            // The panel moved to another Space/device mid-save: the reply
            // describes files that are no longer shown.
            cx.notify();
            return;
        }
        match result {
            Ok(files) => {
                self.context_profile.files = Some(files);
                self.context_profile.editing = false;
                self.context_profile.error = None;
                self.context_profile.notice = Some(saved_label.to_owned());
            }
            Err(error) => {
                self.context_profile.error = Some(error.message);
            }
        }
        cx.notify();
    }

    pub(crate) fn context_profile_agents_dirty(&self, cx: &gpui::App) -> bool {
        if !self.context_profile.editing {
            return false;
        }
        let saved = self
            .context_profile
            .files
            .as_ref()
            .map_or("", |f| f.agents_md.as_str());
        self.context_profile.agents_input.read(cx).text() != saved
    }

    pub(crate) fn context_profile_toml_dirty(&self, cx: &gpui::App) -> bool {
        if !self.context_profile.editing {
            return false;
        }
        let saved = self
            .context_profile
            .files
            .as_ref()
            .map_or("", |f| f.context_toml.as_str());
        self.context_profile.context_toml_input.read(cx).text() != saved
    }

    pub(crate) fn context_profile_draft_dirty(&self, cx: &gpui::App) -> bool {
        self.context_profile_agents_dirty(cx) || self.context_profile_toml_dirty(cx)
    }

    pub(super) fn discard_context_profile_draft(&mut self) {
        self.context_profile.editing = false;
        self.context_profile.error = None;
    }

    /// A file whose preview is truncated or lossy must not be saved from here.
    pub(crate) fn context_profile_read_only(&self) -> bool {
        self.context_profile
            .files
            .as_ref()
            .is_some_and(|files| files.agents_read_only || files.context_toml_read_only)
    }

    pub(crate) fn begin_context_profile_edit(&mut self, cx: &mut Context<Self>) {
        if self.context_profile_read_only() {
            return;
        }
        let (agents_md, context_toml) = match &self.context_profile.files {
            Some(files) => (files.agents_md.clone(), files.context_toml.clone()),
            None => (String::new(), String::new()),
        };
        self.context_profile
            .agents_input
            .update(cx, |input, cx| input.set_text(agents_md, cx));
        self.context_profile
            .context_toml_input
            .update(cx, |input, cx| input.set_text(context_toml, cx));
        self.context_profile.editing = true;
        self.context_profile.error = None;
        self.context_profile.notice = None;
        cx.notify();
    }

    pub(crate) fn cancel_context_profile_edit(&mut self, cx: &mut Context<Self>) {
        if self.context_profile.saving {
            return;
        }
        self.context_profile.editing = false;
        self.context_profile.error = None;
        cx.notify();
    }

    pub(crate) fn insert_context_profile_starter(&mut self, cx: &mut Context<Self>) {
        match self.context_profile.active_tab {
            ProfileFileTab::Agents => {
                self.context_profile
                    .agents_input
                    .update(cx, |input, cx| input.set_text(starter_agents_md(), cx));
            }
            ProfileFileTab::ContextToml => {
                self.context_profile
                    .context_toml_input
                    .update(cx, |input, cx| input.set_text(starter_context_toml(), cx));
            }
        }
        self.context_profile.error = None;
        cx.notify();
    }

    pub(crate) fn save_context_profile(&mut self, cx: &mut Context<Self>) {
        if self.context_profile.saving || self.context_profile_read_only() {
            return;
        }
        let agents_dirty = self.context_profile_agents_dirty(cx);
        let toml_dirty = self.context_profile_toml_dirty(cx);
        if !agents_dirty && !toml_dirty {
            self.context_profile.editing = false;
            cx.notify();
            return;
        }
        let agents_text = self.context_profile.agents_input.read(cx).text().to_owned();
        let toml_text = self
            .context_profile
            .context_toml_input
            .read(cx)
            .text()
            .to_owned();
        if agents_dirty && agents_text.len() > MAX_FILE_BYTES {
            self.context_profile.error = Some(format!(
                "AGENTS.md is {} bytes; the limit is {MAX_FILE_BYTES} bytes.",
                agents_text.len()
            ));
            cx.notify();
            return;
        }
        if toml_dirty && toml_text.len() > MAX_FILE_BYTES {
            self.context_profile.error = Some(format!(
                "context.toml is {} bytes; the limit is {MAX_FILE_BYTES} bytes.",
                toml_text.len()
            ));
            cx.notify();
            return;
        }
        let (expected_agents_hash, expected_toml_hash) = match &self.context_profile.files {
            Some(files) => (files.agents_hash.clone(), files.context_toml_hash.clone()),
            None => (None, None),
        };
        let params = SaveSpaceContextProfileParams {
            space_id: self.space_id.clone(),
            agents_md: agents_dirty.then_some(ContextProfileFileWrite {
                text: agents_text,
                expected_hash: expected_agents_hash,
            }),
            context_toml: toml_dirty.then_some(ContextProfileFileWrite {
                text: toml_text,
                expected_hash: expected_toml_hash,
            }),
        };
        let saved_label = match (agents_dirty, toml_dirty) {
            (true, true) => "Saved .mast/AGENTS.md and .mast/context.toml.",
            (true, false) => "Saved .mast/AGENTS.md.",
            (false, true) => "Saved .mast/context.toml.",
            (false, false) => "",
        };
        self.context_profile.saving = true;
        self.context_profile.error = None;
        self.context_profile.notice = None;
        self.context_profile.save_generation += 1;
        let generation = self.context_profile.save_generation;
        let target = self.context_profile_target(cx);
        let saved_for = (self.space_id.clone(), target.clone());
        let task = self
            .state
            .read(cx)
            .work_outline_actions()
            .save_space_context_profile(params, target);
        cx.spawn(async move |this, cx| {
            let result = task.await;
            this.update(cx, |this, cx| {
                this.apply_save_result(generation, saved_for, saved_label, result, cx)
            })
            .ok();
        })
        .detach();
        cx.notify();
    }

    fn active_profile_sources(
        &self,
        cx: &Context<Self>,
    ) -> (String, String, Vec<ProfileDiagnostic>) {
        let load_diags = self
            .context_profile
            .files
            .as_ref()
            .map(|f| f.diagnostics.clone())
            .unwrap_or_default();
        if self.context_profile.editing {
            (
                self.context_profile.agents_input.read(cx).text().to_owned(),
                self.context_profile
                    .context_toml_input
                    .read(cx)
                    .text()
                    .to_owned(),
                load_diags,
            )
        } else if let Some(files) = &self.context_profile.files {
            (
                files.agents_md.clone(),
                files.context_toml.clone(),
                load_diags,
            )
        } else {
            (String::new(), String::new(), load_diags)
        }
    }

    pub(super) fn render_context_profiles_section(
        &mut self,
        theme: &Theme,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let (agents_md, context_toml, load_diags) = self.active_profile_sources(cx);
        let report = self.context_profile.files.as_ref().map(|_| {
            compile_preview(
                &agents_md,
                &context_toml,
                &load_diags,
                self.context_profile.selected_tier,
            )
        });
        let summary = summary_chips(
            self.context_profile.files.as_ref(),
            self.context_profile.loading,
            report.as_ref(),
        );
        let forced_open = self.context_profile.editing;
        self.section(
            "context-profiles",
            "Context profiles",
            summary,
            forced_open,
            theme,
            cx,
            |this, cx| {
                this.ensure_context_profile(cx);
                this.render_context_profiles_body(report.as_ref(), theme, cx)
                    .into_any_element()
            },
        )
    }

    fn render_context_profiles_body(
        &self,
        report: Option<&PreviewReport>,
        theme: &Theme,
        cx: &mut Context<Self>,
    ) -> gpui::Div {
        let mut body = div()
            .debug_selector(|| "space-context-profiles".into())
            .flex()
            .flex_col()
            .gap(px(8.0));

        // Top bar: file status + actions.
        let file_status = match &self.context_profile.files {
            Some(files) => match (files.agents_exists, files.context_toml_exists) {
                (true, true) => ".mast/AGENTS.md and .mast/context.toml",
                (true, false) => ".mast/AGENTS.md (context.toml not created yet)",
                (false, true) => ".mast/context.toml (AGENTS.md not created yet)",
                (false, false) => "No .mast/AGENTS.md or .mast/context.toml yet",
            },
            None if self.context_profile.loading => "Loading Space context profile files\u{2026}",
            None => ".mast/AGENTS.md and .mast/context.toml",
        };
        // The page has no a11y text nodes, so state is carried by selectors.
        let status_key = match self.context_profile.files.as_ref() {
            Some(f) => match (f.agents_exists, f.context_toml_exists) {
                (true, true) => "both",
                (true, false) => "agents",
                (false, true) => "toml",
                (false, false) => "none",
            },
            None => "loading",
        };
        let sections = report.map_or(0, |r| r.section_count);
        let status_selector = format!("context-profile-status-{status_key}-{sections}-sections");
        let mut actions = div().flex().items_center().gap(px(6.0));
        if self.context_profile.editing {
            let save_label = if self.context_profile.saving {
                "Saving\u{2026}"
            } else {
                "Save"
            };
            actions = actions
                .child(
                    crate::components::button(
                        "context-profile-save",
                        save_label,
                        ButtonVariant::Primary,
                        ButtonSize::Sm,
                        theme,
                    )
                    .debug_selector(|| "context-profile-save".into())
                    .on_click(cx.listener(|this, _, _, cx| this.save_context_profile(cx))),
                )
                .child({
                    let saving = self.context_profile.saving;
                    let cancel = crate::components::button_disabled(
                        "context-profile-cancel",
                        "Cancel",
                        ButtonVariant::Secondary,
                        ButtonSize::Sm,
                        theme,
                        saving,
                    )
                    .debug_selector(|| "context-profile-cancel".into());
                    if saving {
                        cancel
                    } else {
                        cancel.on_click(
                            cx.listener(|this, _, _, cx| this.cancel_context_profile_edit(cx)),
                        )
                    }
                });
        } else {
            let saving = self.context_profile.saving;
            let reload = crate::components::button_disabled(
                "context-profile-reload",
                "Reload",
                ButtonVariant::Secondary,
                ButtonSize::Sm,
                theme,
                saving,
            )
            .debug_selector(|| "context-profile-reload".into());
            actions = actions.child(if saving {
                reload
            } else {
                reload.on_click(cx.listener(|this, _, _, cx| this.reload_context_profile(cx)))
            });
            if self.context_profile_read_only() {
                actions = actions.child(
                    crate::components::outline_detail_text(
                        "Read-only".into(),
                        11.0,
                        theme.warning,
                        theme,
                    )
                    .debug_selector(|| "context-profile-read-only".into()),
                );
            } else if !self.context_profile.loading || self.context_profile.files.is_some() {
                actions = actions.child(
                    crate::components::button(
                        "context-profile-edit",
                        "Edit files",
                        ButtonVariant::Secondary,
                        ButtonSize::Sm,
                        theme,
                    )
                    .debug_selector(|| "context-profile-edit".into())
                    .on_click(cx.listener(|this, _, _, cx| this.begin_context_profile_edit(cx))),
                );
            }
        }
        body = body.child(
            div()
                .flex()
                .items_center()
                .justify_between()
                .gap(px(8.0))
                .child(
                    crate::components::outline_detail_text(
                        file_status.into(),
                        11.0,
                        theme.text_muted,
                        theme,
                    )
                    .debug_selector(move || status_selector.clone()),
                )
                .child(actions),
        );

        if self.context_profile_read_only() {
            body = body.child(
                crate::components::outline_notice_box(theme.warning, theme)
                    .debug_selector(|| "context-profile-read-only-warning".into())
                    .child(crate::components::outline_detail_text(
                        format!(
                            "A file is over {MAX_FILE_BYTES} bytes or not valid UTF-8, so only a preview is shown. Editing is disabled to avoid losing data; edit it in a text editor."
                        ),
                        11.0,
                        theme.warning,
                        theme,
                    )),
            );
        }
        if let Some(error) = &self.context_profile.error {
            body = body.child(
                crate::components::outline_notice_box(theme.warning, theme)
                    .debug_selector(|| "context-profile-error".into())
                    .child(crate::components::outline_detail_text(
                        error.clone(),
                        11.0,
                        theme.warning,
                        theme,
                    )),
            );
        }
        if let Some(notice) = &self.context_profile.notice {
            let notice_selector = format!(
                "context-profile-notice-{}",
                if notice == RELOADED_NOTICE {
                    "reloaded"
                } else if notice.contains("AGENTS.md") && notice.contains("context.toml") {
                    "both"
                } else if notice.contains("AGENTS.md") {
                    "agents"
                } else {
                    "toml"
                }
            );
            body = body.child(
                crate::components::outline_detail_text(
                    notice.clone(),
                    11.0,
                    theme.text_muted,
                    theme,
                )
                .debug_selector(move || notice_selector.clone()),
            );
        }

        // Diagnostics (parse or file-load issues).
        if let Some(report) = report.filter(|r| !r.diagnostics.is_empty()) {
            let mut diag_box = crate::components::outline_notice_box(theme.warning, theme)
                .debug_selector(|| "context-profile-diagnostics".into());
            for diag in &report.diagnostics {
                let color = match diag.severity {
                    DiagnosticSeverity::Error => theme.danger,
                    DiagnosticSeverity::Warning => theme.warning,
                };
                diag_box = diag_box.child(crate::components::outline_detail_text(
                    format_diagnostic(diag),
                    10.5,
                    color,
                    theme,
                ));
            }
            body = body.child(diag_box);
        }

        // File editor tabs (when editing).
        if self.context_profile.editing {
            body = body.child(self.render_context_profile_editor(theme, cx));
        }

        // Compiled slice per role table + selected role detail.
        if let Some(report) = report {
            body = body.child(self.render_role_slices(report, theme, cx));
        }

        body
    }

    fn render_context_profile_editor(&self, theme: &Theme, cx: &mut Context<Self>) -> gpui::Div {
        let active_tab = self.context_profile.active_tab;
        let agents_dirty = self.context_profile_agents_dirty(cx);
        let toml_dirty = self.context_profile_toml_dirty(cx);
        let active_input = match active_tab {
            ProfileFileTab::Agents => &self.context_profile.agents_input,
            ProfileFileTab::ContextToml => &self.context_profile.context_toml_input,
        };
        let active_bytes = active_input.read(cx).text().len();
        let over_limit = active_bytes > MAX_FILE_BYTES;
        let is_empty = active_input.read(cx).text().trim().is_empty();

        let agents_label = if agents_dirty {
            ".mast/AGENTS.md \u{2022}"
        } else {
            ".mast/AGENTS.md"
        };
        let toml_label = if toml_dirty {
            ".mast/context.toml \u{2022}"
        } else {
            ".mast/context.toml"
        };

        let mut tab_bar = div()
            .flex()
            .items_center()
            .justify_between()
            .gap(px(8.0))
            .child(
                div()
                    .flex()
                    .items_center()
                    .gap(px(4.0))
                    .child(
                        crate::components::overview_group_button(
                            "context-profile-tab-agents".into(),
                            active_tab == ProfileFileTab::Agents,
                            theme,
                        )
                        .debug_selector(|| "context-profile-tab-agents".into())
                        .child(agents_label)
                        .on_click(cx.listener(|this, _, _, cx| {
                            this.context_profile.active_tab = ProfileFileTab::Agents;
                            cx.notify();
                        })),
                    )
                    .child(
                        crate::components::overview_group_button(
                            "context-profile-tab-toml".into(),
                            active_tab == ProfileFileTab::ContextToml,
                            theme,
                        )
                        .debug_selector(|| "context-profile-tab-toml".into())
                        .child(toml_label)
                        .on_click(cx.listener(|this, _, _, cx| {
                            this.context_profile.active_tab = ProfileFileTab::ContextToml;
                            cx.notify();
                        })),
                    ),
            );

        let mut right_meta = div().flex().items_center().gap(px(6.0));
        if is_empty {
            right_meta = right_meta.child(
                crate::components::button(
                    "context-profile-starter",
                    "Insert starter",
                    ButtonVariant::Ghost,
                    ButtonSize::Sm,
                    theme,
                )
                .debug_selector(|| "context-profile-starter".into())
                .on_click(cx.listener(|this, _, _, cx| this.insert_context_profile_starter(cx))),
            );
        }
        right_meta = right_meta.child(crate::components::outline_detail_text(
            format!("{active_bytes} / {MAX_FILE_BYTES} B"),
            10.5,
            if over_limit {
                theme.danger
            } else {
                theme.text_muted
            },
            theme,
        ));
        tab_bar = tab_bar.child(right_meta);

        let hint = match active_tab {
            ProfileFileTab::Agents => {
                "Tag headings with <!-- mast: roles=worker,reviewer tiers=1,2 priority=high -->."
            }
            ProfileFileTab::ContextToml => {
                "Configure [profile.default] and [profile.<role>] tables (budget_tokens, deliver, capabilities, servers)."
            }
        };

        crate::components::outline_card_frame(theme)
            .debug_selector(|| "context-profile-editor".into())
            .gap(px(5.0))
            .child(tab_bar)
            .child(crate::components::outline_detail_text(
                hint.into(),
                10.5,
                theme.text_muted,
                theme,
            ))
            .child(
                crate::components::outline_input_frame(active_input, theme)
                    .debug_selector(|| "context-profile-input".into()),
            )
    }

    fn render_role_slices(
        &self,
        report: &PreviewReport,
        theme: &Theme,
        cx: &mut Context<Self>,
    ) -> gpui::Div {
        let selected_role = self.context_profile.selected_role;
        let selected_tier = self.context_profile.selected_tier;

        let mut tier_group = crate::components::overview_group_frame(theme);
        for tier in [PacketTier::Tier1, PacketTier::Tier2, PacketTier::Tier3] {
            let label = tier_label(tier);
            let id = format!(
                "context-profile-tier-{}",
                label.replace(' ', "").to_lowercase()
            );
            tier_group = tier_group.child(
                crate::components::overview_group_button(
                    SharedString::from(id.clone()),
                    selected_tier == tier,
                    theme,
                )
                .debug_selector(move || id.clone())
                .child(label)
                .on_click(cx.listener(move |this, _, _, cx| {
                    this.context_profile.selected_tier = tier;
                    cx.notify();
                })),
            );
        }

        let header = div()
            .flex()
            .items_center()
            .justify_between()
            .gap(px(8.0))
            .child(crate::components::outline_detail_text(
                if self.context_profile.editing {
                    "Compiled slices (live draft)".into()
                } else {
                    "Compiled slices by role".into()
                },
                11.5,
                theme.text,
                theme,
            ))
            .child(tier_group);

        let mut rows = crate::components::outline_list_frame(theme)
            .debug_selector(|| "context-profile-role-table".into());

        for (index, entry) in report.roles.iter().enumerate() {
            let role = entry.role;
            let role_name = role.as_str();
            let active = role == selected_role;
            let kept = entry.slice.uses.iter().filter(|u| u.kept).count();
            let dropped = entry.slice.dropped.len();
            let token_text = if !entry.profile.deliver {
                "off \u{b7} 0 tok".to_owned()
            } else {
                format!("{} / {} tok", entry.slice.tokens, entry.slice.budget_tokens)
            };
            let section_text = if !entry.profile.deliver {
                "no delivery".to_owned()
            } else if dropped > 0 {
                format!("{kept} kept \u{b7} {dropped} dropped")
            } else {
                format!("{kept} kept")
            };
            let token_color = if entry.slice.over_budget {
                theme.warning
            } else if !entry.profile.deliver {
                theme.text_muted
            } else {
                theme.text
            };
            let row_id = format!("context-profile-role-{role_name}");
            let row = div()
                .id(SharedString::from(row_id.clone()))
                .debug_selector(move || row_id.clone())
                .flex()
                .items_center()
                .justify_between()
                .gap(px(8.0))
                .px(px(8.0))
                .py(px(5.0))
                .cursor_pointer()
                .when(index > 0, |el| {
                    el.border_t_1().border_color(theme.border.opacity(0.6))
                })
                .when(active, |el| el.bg(theme.element_active))
                .when(!active, |el| el.hover(|el| el.bg(theme.element_hover)))
                .on_click(cx.listener(move |this, _, _, cx| {
                    this.context_profile.selected_role = role;
                    cx.notify();
                }))
                .child(
                    crate::components::outline_detail_text(
                        role_name.to_owned(),
                        11.5,
                        if active { theme.text } else { theme.text_muted },
                        theme,
                    )
                    .w(px(96.0)),
                )
                .child(
                    div()
                        .flex()
                        .items_center()
                        .gap(px(8.0))
                        .child(crate::components::outline_detail_text(
                            token_text,
                            11.0,
                            token_color,
                            theme,
                        ))
                        .when(entry.slice.over_budget, |el| {
                            el.child(
                                crate::components::outline_metadata_tag(
                                    theme.warning,
                                    theme.warning.opacity(0.14),
                                    5.0,
                                )
                                .child("over budget"),
                            )
                        })
                        .child(crate::components::outline_detail_text(
                            section_text,
                            10.5,
                            theme.text_muted,
                            theme,
                        )),
                );
            rows = rows.child(row);
        }

        let mut container = div()
            .flex()
            .flex_col()
            .gap(px(6.0))
            .child(header)
            .child(rows);

        if let Some(selected) = report.roles.iter().find(|r| r.role == selected_role) {
            container =
                container.child(self.render_selected_slice_detail(selected, selected_tier, theme));
        }

        container
    }

    fn render_selected_slice_detail(
        &self,
        entry: &RolePreview,
        tier: PacketTier,
        theme: &Theme,
    ) -> gpui::Div {
        let heading = format!(
            "Slice \u{b7} {} \u{b7} {} \u{b7} {} / {} tok",
            entry.role.as_str(),
            tier_label(tier),
            entry.slice.tokens,
            entry.slice.budget_tokens,
        );
        let mut detail = crate::components::outline_card_frame(theme)
            .debug_selector(|| "context-profile-slice-detail".into())
            .child(crate::components::outline_detail_text(
                heading, 11.5, theme.text, theme,
            ));

        if let Some(knobs) = profile_knobs_summary(&entry.profile) {
            detail = detail.child(crate::components::outline_detail_text(
                knobs,
                10.5,
                theme.text_muted,
                theme,
            ));
        }

        if !entry.slice.uses.is_empty() {
            let mut pills = div().flex().flex_wrap().gap(px(4.0));
            for section in &entry.slice.uses {
                let (fg, bg) = if section.kept {
                    (theme.text, theme.element_hover.opacity(0.6))
                } else {
                    (theme.text_muted, theme.element_hover.opacity(0.25))
                };
                pills = pills.child(
                    crate::components::outline_metadata_tag(fg, bg, 5.0)
                        .child(format_section_use(section)),
                );
            }
            detail = detail.child(pills);
        }

        let preview_text = if !entry.profile.deliver {
            "Delivery is disabled for this role (deliver = false).".to_owned()
        } else if entry.slice.text.is_empty() {
            "No sections match this role and tier.".to_owned()
        } else {
            entry.slice.text.clone()
        };
        let is_placeholder = !entry.profile.deliver || entry.slice.text.is_empty();
        detail = detail.child(
            crate::components::outline_code_block(preview_text, is_placeholder, theme)
                .debug_selector(|| "context-profile-slice-text".into()),
        );

        detail
    }
}

#[cfg(feature = "snapshot")]
impl WorkItemDetails {
    /// Seed `.mast/AGENTS.md` and `.mast/context.toml` for offline UI previews.
    pub(crate) fn set_preview_context_profile(
        &mut self,
        files: SpaceContextProfileFiles,
        open_editor: bool,
        cx: &mut Context<Self>,
    ) {
        self.context_profile.requested_for =
            Some((self.space_id.clone(), self.context_profile_target(cx)));
        self.context_profile.loading = false;
        self.context_profile.files = Some(files);
        self.reveal_section("context-profiles", cx);
        if open_editor {
            self.begin_context_profile_edit(cx);
        }
        cx.notify();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const SAMPLE_AGENTS: &str = "\
# Space Rules
<!-- mast: roles=worker,reviewer priority=high -->
Keep commits small and free of agent attribution.

## Desktop Cargo
<!-- mast: roles=worker priority=normal -->
Run Cargo only on assigned desktop slots.

## Repository Map
<!-- mast: roles=worker tiers=2,3 priority=low -->
Proto owns wire types; engine owns RPCs; UI owns GPUI panels.
";

    const SAMPLE_TOML: &str = "\
[profile.default]
budget_tokens = 800

[profile.worker]
capabilities = [\"shell\", \"edit\", \"search\"]
memory_index = \"off\"

[profile.interactive]
deliver = false
";

    #[test]
    fn compile_preview_computes_per_role_slices_and_respects_tiers_and_deliver() {
        let tier2 = compile_preview(SAMPLE_AGENTS, SAMPLE_TOML, &[], PacketTier::Tier2);
        assert_eq!(tier2.section_count, 3);
        assert!(tier2.diagnostics.is_empty());
        assert_eq!(tier2.roles.len(), ProfileRole::ALL.len());

        let worker = tier2
            .roles
            .iter()
            .find(|r| r.role == ProfileRole::Worker)
            .unwrap();
        assert!(worker.profile.deliver);
        assert!(worker.slice.tokens > 0);
        assert_eq!(worker.slice.budget_tokens, 800);
        assert_eq!(worker.slice.uses.iter().filter(|u| u.kept).count(), 3);

        let reviewer = tier2
            .roles
            .iter()
            .find(|r| r.role == ProfileRole::Reviewer)
            .unwrap();
        assert_eq!(reviewer.slice.uses.iter().filter(|u| u.kept).count(), 1);

        let interactive = tier2
            .roles
            .iter()
            .find(|r| r.role == ProfileRole::Interactive)
            .unwrap();
        assert!(!interactive.profile.deliver);
        assert_eq!(interactive.slice.tokens, 0);
        assert!(interactive.slice.text.is_empty());

        // Tier 1 drops the tiers=2,3 section and records it in dropped.
        let tier1 = compile_preview(SAMPLE_AGENTS, SAMPLE_TOML, &[], PacketTier::Tier1);
        let worker_t1 = tier1
            .roles
            .iter()
            .find(|r| r.role == ProfileRole::Worker)
            .unwrap();
        assert_eq!(worker_t1.slice.uses.iter().filter(|u| u.kept).count(), 2);
        assert_eq!(worker_t1.slice.dropped, vec!["Repository Map"]);
    }

    #[test]
    fn summary_chips_report_unconfigured_configured_and_diagnostics() {
        assert_eq!(
            summary_chips(None, true, None)
                .iter()
                .map(|c| c.label.as_ref())
                .collect::<Vec<_>>(),
            ["loading"]
        );

        let missing = SpaceContextProfileFiles {
            space_id: "s1".into(),
            ..Default::default()
        };
        assert_eq!(
            summary_chips(Some(&missing), false, None)
                .iter()
                .map(|c| c.label.as_ref())
                .collect::<Vec<_>>(),
            ["not configured"]
        );

        let present = SpaceContextProfileFiles {
            space_id: "s1".into(),
            agents_md: SAMPLE_AGENTS.into(),
            agents_exists: true,
            context_toml: SAMPLE_TOML.into(),
            context_toml_exists: true,
            ..Default::default()
        };
        let report = compile_preview(
            &present.agents_md,
            &present.context_toml,
            &[],
            PacketTier::Tier2,
        );
        let chips = summary_chips(Some(&present), false, Some(&report));
        assert_eq!(chips[0].label.as_ref(), "3 sections");
        assert!(chips[1].label.ends_with(" tok (worker)"));
        assert_eq!(chips[1].tone, SummaryTone::Neutral);

        let bad_report = compile_preview(
            SAMPLE_AGENTS,
            "[profile.worker\nbroken",
            &[],
            PacketTier::Tier2,
        );
        let bad_chips = summary_chips(Some(&present), false, Some(&bad_report));
        assert!(
            bad_chips
                .iter()
                .any(|c| c.label.as_ref() == "1 error" && c.tone == SummaryTone::Warning)
        );
    }

    #[test]
    fn profile_knobs_summary_formats_non_default_fields() {
        let (_, _) = context_profile::parse_agents(SAMPLE_AGENTS);
        let (profiles, _) = context_profile::parse_profiles(SAMPLE_TOML);
        let worker = profiles.for_role(ProfileRole::Worker);
        let summary = profile_knobs_summary(&worker).unwrap();
        assert!(
            summary.contains("capabilities: [shell, edit, search]"),
            "{summary}"
        );
        assert!(summary.contains("memory index: off"), "{summary}");

        let interactive = profiles.for_role(ProfileRole::Interactive);
        assert_eq!(
            profile_knobs_summary(&interactive).as_deref(),
            Some("deliver: off")
        );
    }

    #[gpui::test]
    fn edit_mode_tracks_unsaved_drafts_and_inserts_starters(cx: &mut gpui::TestAppContext) {
        use gpui::AppContext;
        let state = cx.new(|_| crate::state::AppState::new());
        let details = cx.new(|cx| {
            WorkItemDetails::new(
                state,
                gpui::WeakEntity::new_invalid(),
                "s1".into(),
                "".into(),
                cx,
            )
        });
        details.update(cx, |details, cx| {
            details.context_profile.files = Some(SpaceContextProfileFiles {
                space_id: "s1".into(),
                ..Default::default()
            });
            assert!(!details.has_unsaved_draft(cx));
            details
                .context_profile
                .files
                .as_mut()
                .unwrap()
                .agents_read_only = true;
            details.begin_context_profile_edit(cx);
            assert!(
                !details.context_profile.editing,
                "read-only previews cannot be edited"
            );
            details
                .context_profile
                .files
                .as_mut()
                .unwrap()
                .agents_read_only = false;
            details.begin_context_profile_edit(cx);
            assert!(
                !details.has_unsaved_draft(cx),
                "unchanged buffer is not dirty"
            );

            details.insert_context_profile_starter(cx);
            assert!(details.context_profile_agents_dirty(cx));
            assert!(details.has_unsaved_draft(cx));

            details.context_profile.active_tab = ProfileFileTab::ContextToml;
            details.insert_context_profile_starter(cx);
            assert!(details.context_profile_toml_dirty(cx));

            details.cancel_context_profile_edit(cx);
            assert!(!details.has_unsaved_draft(cx));
        });
    }

    fn details_for_test(cx: &mut gpui::TestAppContext) -> Entity<WorkItemDetails> {
        use gpui::AppContext;
        let state = cx.new(|_| crate::state::AppState::new());
        cx.new(|cx| {
            WorkItemDetails::new(
                state,
                gpui::WeakEntity::new_invalid(),
                "s1".into(),
                "".into(),
                cx,
            )
        })
    }

    fn files(space: &str, agents: &str) -> SpaceContextProfileFiles {
        SpaceContextProfileFiles {
            space_id: space.into(),
            agents_md: agents.into(),
            ..Default::default()
        }
    }

    #[gpui::test]
    fn reload_and_cancel_are_ignored_while_a_save_runs(cx: &mut gpui::TestAppContext) {
        let details = details_for_test(cx);
        details.update(cx, |details, cx| {
            details.context_profile.files = Some(files("s1", "saved"));
            details.begin_context_profile_edit(cx);
            details.context_profile.saving = true;
            let fetches = details.context_profile.fetch_generation;

            details.cancel_context_profile_edit(cx);
            assert!(
                details.context_profile.editing,
                "Cancel is disabled mid-save"
            );

            details.reload_context_profile(cx);
            assert_eq!(
                details.context_profile.fetch_generation, fetches,
                "Reload is disabled mid-save"
            );
            assert!(!details.context_profile.loading);
        });
    }

    #[gpui::test]
    fn a_fetch_never_strands_a_running_save_or_the_reverse(cx: &mut gpui::TestAppContext) {
        let details = details_for_test(cx);
        details.update(cx, |details, cx| {
            let target = (details.space_id.clone(), None);
            details.context_profile.requested_for = Some(target.clone());
            details.context_profile.files = Some(files("s1", "old"));
            details.begin_context_profile_edit(cx);
            details.context_profile.saving = true;
            details.context_profile.save_generation = 1;
            // A fetch starts and finishes while the save is still in flight.
            details.context_profile.loading = true;
            details.context_profile.fetch_generation = 1;
            details.apply_fetch_result(1, Ok(files("s1", "fetched")), cx);
            assert!(!details.context_profile.loading);
            assert!(
                details.context_profile.saving,
                "fetch must not touch saving"
            );

            details.apply_save_result(1, target, "Saved.", Ok(files("s1", "new")), cx);
            assert!(!details.context_profile.saving, "save reply clears saving");
            assert!(!details.context_profile.editing);
            assert_eq!(
                details.context_profile.files.as_ref().unwrap().agents_md,
                "new"
            );
        });
    }

    #[gpui::test]
    fn switching_target_mid_save_drops_the_reply_but_clears_saving(cx: &mut gpui::TestAppContext) {
        let details = details_for_test(cx);
        details.update(cx, |details, cx| {
            let saved_for = (details.space_id.clone(), Some("device-a".to_owned()));
            details.context_profile.requested_for = Some(saved_for.clone());
            details.context_profile.files = Some(files("s1", "a"));
            details.context_profile.saving = true;
            details.context_profile.save_generation = 1;
            // The user switches to another device; its fetch lands first.
            details.context_profile.requested_for =
                Some((details.space_id.clone(), Some("device-b".to_owned())));
            details.context_profile.fetch_generation = 2;
            details.apply_fetch_result(2, Ok(files("s1", "b")), cx);

            details.apply_save_result(1, saved_for, "Saved.", Ok(files("s1", "a-new")), cx);
            assert!(!details.context_profile.saving, "saving must not stick");
            let shown = &details.context_profile.files.as_ref().unwrap().agents_md;
            assert_eq!(shown, "b", "the other target's files stay on screen");
            assert!(details.context_profile.notice.is_none());
        });
    }

    #[gpui::test]
    fn only_a_reload_reply_posts_the_reloaded_notice(cx: &mut gpui::TestAppContext) {
        let details = details_for_test(cx);
        details.update(cx, |details, cx| {
            details.context_profile.fetch_generation = 1;
            details.apply_fetch_result(1, Ok(files("s1", "a")), cx);
            assert!(
                details.context_profile.notice.is_none(),
                "plain fetch is silent"
            );

            details.context_profile.reload_in_flight = true;
            details.context_profile.fetch_generation = 2;
            details.apply_fetch_result(2, Ok(files("s1", "b")), cx);
            assert_eq!(
                details.context_profile.notice.as_deref(),
                Some(RELOADED_NOTICE)
            );
            assert!(!details.context_profile.reload_in_flight);
        });
    }
}
