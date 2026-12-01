//! Space friction reports.
use super::{DetailsEvent, WorkItemDetails};
use crate::theme::Theme;
use gpui::{AnyElement, Context, SharedString, div, prelude::*, px};
use mast_proto::{
    FrictionKind, FrictionReport, FrictionSource, FrictionStatus,
    LedgerDecider, ListApprovalLedgerParams, ListFrictionReportsParams,
};
use std::collections::HashSet;

fn friction_markdown(reports: &[FrictionReport]) -> String {
    fn value(value: Option<&str>) -> &str {
        value
            .filter(|value| !value.trim().is_empty())
            .unwrap_or("n/a")
    }
    reports.iter().map(|report| {
        let date = chrono::DateTime::<chrono::Utc>::from_timestamp_millis(report.provenance.created_at)
            .map(|date| date.format("%Y-%m-%d %H:%M").to_string())
            .unwrap_or_else(|| "n/a".to_owned());
        format!("## {date} {}\n- Friction: {}\n- Approval requested: {}\n- Why approval was needed: {}\n- Workaround used: {}\n- Suggested rule/tooling improvement: {}\n- Kind: {}\n- Severity: {}\n- Created at: {}\n- Links: {}",
            report.summary, value(Some(&report.what_happened)),
            value(report.approval.as_ref().map(|approval| approval.command.as_str())),
            value(report.approval.as_ref().map(|approval| approval.why.as_str())),
            value(report.workaround.as_deref()), value(report.suggestion.as_deref()),
            serde_json::to_value(report.kind).unwrap().as_str().unwrap_or("workflow"),
            report.severity.map(|s| serde_json::to_value(s).unwrap().as_str().unwrap_or("n/a").to_owned()).unwrap_or_else(|| "n/a".into()), report.provenance.created_at, serde_json::to_string(&report.links).unwrap())
    }).collect::<Vec<_>>().join("\n\n")
}

/// How an approval ended, as the row shows it. A row keeps only the last answer.
fn outcome_label(answer: Option<bool>) -> &'static str {
    match answer {
        Some(true) => "approved",
        Some(false) => "denied",
        None => "no answer recorded",
    }
}

/// Whether a report passes the Approvals filter and the search box. Every word
/// of the search must appear in the summary (which names the rule that
/// decided), the harness, what happened, or the command, reason and outcome.
fn friction_matches(report: &FrictionReport, approvals_only: bool, query: &str) -> bool {
    if approvals_only && !(report.kind == FrictionKind::Permission && report.approval.is_some()) {
        return false;
    }
    let outcome = report.approval.as_ref().map(|approval| outcome_label(approval.answer));
    let fields = [
        Some(report.summary.as_str()),
        Some(report.provenance.harness.as_str()),
        Some(report.what_happened.as_str()),
        report.approval.as_ref().map(|approval| approval.command.as_str()),
        report.approval.as_ref().map(|approval| approval.why.as_str()),
        outcome,
    ];
    query.split_whitespace().all(|word| {
        let word = word.to_lowercase();
        fields.iter().flatten().any(|field| field.to_lowercase().contains(&word))
    })
}

const LEDGER_PAGE_SIZE: usize = 50;

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ledger_search_matches_command_outcome_and_decider() {
        let entry: mast_proto::ApprovalLedgerEntry = serde_json::from_value(serde_json::json!({
            "id": "e", "spaceId": "s", "chatId": "c", "requestId": "r", "harness": "codex",
            "command": "cargo nextest run", "source": "prompt", "requestedAt": 1,
            "decision": "denied", "decider": "space_rule", "ruleId": "rule-7"
        })).unwrap();
        assert!(entry.matches_query(""));
        assert!(entry.matches_query("NEXTEST denied"));
        assert!(entry.matches_query("space rule-7"));
        assert!(!entry.matches_query("allowed"));
    }

    #[test]
    fn friction_export_import_preserves_fields() {
        let report: FrictionReport = serde_json::from_value(serde_json::json!({
            "id": "one", "kind": "bug", "summary": "Build failed", "whatHappened": "Compiler failed",
            "workaround": "Retry", "suggestion": "Update docs", "severity": "high", "approval": null,
            "links": [{"label":"guide", "target":{"type":"file", "path":"/tmp/guide.md"}}],
            "provenance": {"chatId":"chat", "harness":"codex", "model":null, "spaceId":"space", "createdAt":123456, "source":"agent"},
            "fingerprint":"one", "occurrences":1, "lastSeen":0, "status":"open"
        })).unwrap();
        let parsed = mast_engine::friction_import::parse_friction_markdown(&friction_markdown(std::slice::from_ref(&report)));
        assert!(parsed.skipped.is_empty());
        let entry = &parsed.reports[0];
        assert_eq!(entry.kind, report.kind);
        assert_eq!(entry.severity, report.severity);
        assert_eq!(entry.summary, report.summary);
        assert_eq!(entry.what_happened, report.what_happened);
        assert_eq!(entry.workaround, report.workaround);
        assert_eq!(entry.suggestion, report.suggestion);
        assert_eq!(entry.links, report.links);
        assert_eq!(entry.created_at, report.provenance.created_at);
    }

    #[test]
    fn friction_export_markdown_snapshot() {
        let report: FrictionReport = serde_json::from_value(serde_json::json!({
            "id": "one", "kind": "bug", "summary": "Build failed", "whatHappened": "Compiler failed",
            "workaround": "Retry", "suggestion": null, "approval": {"command": "cargo build", "why": "Network access"},
            "provenance": {"chatId": "chat", "harness": "codex", "model": null, "spaceId": "space", "createdAt": 0, "source": "agent"},
            "fingerprint": "one", "occurrences": 1, "lastSeen": 0, "status": "open"
        })).unwrap();
        assert_eq!(
            friction_markdown(&[report]),
            "## 1970-01-01 00:00 Build failed\n- Friction: Compiler failed\n- Approval requested: cargo build\n- Why approval was needed: Network access\n- Workaround used: Retry\n- Suggested rule/tooling improvement: n/a\n- Kind: bug\n- Severity: n/a\n- Created at: 0\n- Links: []"
        );
    }
}

impl FrictionDetailsState {
    pub(super) fn collapse(&mut self) {
        self.expanded.clear();
    }
}

#[derive(Default)]
pub(super) struct FrictionDetailsState {
    status: Option<FrictionStatus>,
    all_spaces: bool,
    settings: Option<mast_proto::FrictionSettings>,
    space_id: Option<String>,
    requested: bool,
    reports: Option<Vec<FrictionReport>>,
    error: Option<String>,
    expanded: HashSet<String>,
    picker: Option<String>,
    /// Show only Permission reports that carry a command.
    approvals_only: bool,
    /// The per-request ledger, loaded with the Approvals filter. `None` while
    /// loading, or when the engine has no ledger (an older engine).
    ledger: Option<mast_proto::ListApprovalLedgerResult>,
    ledger_generation: u64,
    ledger_offset: usize,
    generation: u64,
    import_preview: Option<(String, String, mast_proto::ImportFrictionResult)>,
}

impl WorkItemDetails {
    fn set_friction_capture(&mut self, enabled: bool, cx: &mut Context<Self>) {
        let Some(mut settings) = self.friction.settings.clone() else { return; };
        settings.auto_capture = enabled;
        let task = self.state.read(cx).work_outline_actions().set_friction_settings(settings);
        cx.spawn(async move |this, cx| {
            let result = task.await;
            this.update(cx, |this, cx| {
                match result {
                    Ok(settings) => this.friction.settings = Some(settings),
                    Err(error) => cx.emit(DetailsEvent::Notice { text: error.message, error: true }),
                }
                cx.notify();
            }).ok();
        }).detach();
    }

    fn load_friction_settings(&mut self, cx: &mut Context<Self>) {
        let space_id = self.space_id.clone();
        let task = self.state.read(cx).work_outline_actions().get_friction_settings();
        cx.spawn(async move |this, cx| {
            let result = task.await;
            this.update(cx, |this, cx| {
                if this.space_id != space_id { return; }
                if let Ok(settings) = result { this.friction.settings = Some(settings); }
                cx.notify();
            }).ok();
        }).detach();
    }

    fn set_friction_grant(&mut self, enabled: bool, cx: &mut Context<Self>) {
        let task = self.state.read(cx).work_outline_actions().set_friction_read_grant(&self.space_id, enabled);
        cx.spawn(async move |this, cx| {
            let result = task.await;
            this.update(cx, |this, cx| {
                match result {
                    Ok(settings) => {
                        this.friction.settings = Some(settings);
                        if !enabled { this.friction.all_spaces = false; this.fetch_friction(cx); }
                    }
                    Err(error) => cx.emit(DetailsEvent::Notice { text: error.message, error: true }),
                }
                cx.notify();
            }).ok();
        }).detach();
    }

    fn fetch_friction(&mut self, cx: &mut Context<Self>) {
        self.friction.requested = true;
        self.friction.reports = None;
        self.friction.error = None;
        self.friction.generation += 1;
        let generation = self.friction.generation;
        let task = self
            .state
            .read(cx)
            .work_outline_actions()
            .list_friction_reports(ListFrictionReportsParams {
                space_id: self.space_id.clone(),
                all_spaces: self.friction.all_spaces,
                kind: None,
                status: self.friction.status,
                harness: None,
                model: None,
                since: None,
                limit: None,
            });
        cx.spawn(async move |this, cx| {
            let result = task.await;
            this.update(cx, |this, cx| {
                if this.friction.generation != generation {
                    return;
                }
                match result {
                    Ok(reports) => this.friction.reports = Some(reports),
                    Err(error) if this.friction.all_spaces && error.message.contains("Turn on Read Mast friction from all Spaces") => {
                        this.friction.all_spaces = false;
                        this.friction.settings = None;
                        this.load_friction_settings(cx);
                        this.fetch_friction(cx);
                    }
                    Err(error) => this.friction.error = Some(error.message),
                }
                cx.notify();
            })
            .ok();
        })
        .detach();
    }

    /// `MAST_PREVIEW_APPROVAL_LEDGER=1`: the Approvals view with its reports and
    /// request list already loaded, so the preview needs no engine.
    pub(crate) fn set_preview_approval_ledger(&mut self, reports: Vec<FrictionReport>, ledger: mast_proto::ListApprovalLedgerResult, cx: &mut Context<Self>) {
        self.friction.space_id = Some(self.space_id.clone());
        self.friction.requested = true;
        self.friction.settings = Some(mast_proto::FrictionSettings { auto_capture: false, ..Default::default() });
        self.friction.reports = Some(reports);
        self.friction.approvals_only = true;
        self.friction.ledger = Some(ledger);
        cx.notify();
    }

    pub(super) fn approval_search_edited(&mut self, cx: &mut Context<Self>) {
        if self.friction.approvals_only {
            self.fetch_approval_ledger(0, cx);
        }
        cx.notify();
    }

    fn fetch_approval_ledger(&mut self, offset: usize, cx: &mut Context<Self>) {
        self.friction.ledger = None;
        self.friction.ledger_offset = offset;
        self.friction.ledger_generation += 1;
        let generation = self.friction.ledger_generation;
        let query = self.friction_search_input.read(cx).text().trim().to_owned();
        let task = self.state.read(cx).work_outline_actions().list_approval_ledger(ListApprovalLedgerParams {
            space_id: self.space_id.clone(),
            query: (!query.is_empty()).then_some(query),
            decision: None,
            limit: Some(LEDGER_PAGE_SIZE),
            offset,
        });
        cx.spawn(async move |this, cx| {
            let result = task.await;
            this.update(cx, |this, cx| {
                if this.friction.ledger_generation != generation { return; }
                // An engine without the ledger answers with an error: the
                // aggregated rows below stay as they are.
                this.friction.ledger = result.ok();
                cx.notify();
            }).ok();
        }).detach();
    }

    /// "Every request": one line per approval request, newest first.
    fn approval_ledger_section(&self, query: &str, theme: &Theme, cx: &mut Context<Self>) -> Option<gpui::Div> {
        let ledger = self.friction.ledger.as_ref()?;
        let offset = self.friction.ledger_offset;
        if ledger.total == 0 && query.trim().is_empty() && offset == 0 {
            return None;
        }
        let end = offset.saturating_add(ledger.entries.len());
        let mut section = div().debug_selector(|| "approval-ledger".into()).flex().flex_col().gap(px(3.0)).child(
            crate::components::outline_secondary_text(
                if ledger.entries.is_empty() {
                    "Every request".into()
                } else {
                    format!("Every request: {}–{} of {}. Rows below this list show each command once, with its last outcome.", offset + 1, end, ledger.total)
                }, theme),
        );
        if ledger.entries.is_empty() {
            section = section.child(crate::components::outline_secondary_text("No requests match.".into(), theme).debug_selector(|| "approval-ledger-no-match".into()));
        }
        if offset > 0 || end < ledger.total {
            let mut pages = div().flex().gap(px(8.0));
            if offset > 0 {
                pages = pages.child(crate::work_outline::hints::details_button("ledger-previous", "Previous", theme)
                    .debug_selector(|| "ledger-previous".into())
                    .on_click(cx.listener(move |this, _, _, cx| this.fetch_approval_ledger(offset.saturating_sub(LEDGER_PAGE_SIZE), cx))));
            }
            if end < ledger.total {
                pages = pages.child(crate::work_outline::hints::details_button("ledger-next", "Next", theme)
                    .debug_selector(|| "ledger-next".into())
                    .on_click(cx.listener(move |this, _, _, cx| this.fetch_approval_ledger(offset + LEDGER_PAGE_SIZE, cx))));
            }
            section = section.child(pages);
        }
        let now = chrono::Utc::now();
        for (index, entry) in ledger.entries.iter().enumerate() {
            let selector = format!("ledger-row-{}", entry.id);
            let line = format!(
                "{} · {} · {}{}",
                entry.decision.label(),
                entry.decider.map_or("not decided", LedgerDecider::label),
                entry.command,
                if entry.redacted { " (redacted)" } else { "" },
            );
            let meta = format!("{} · {}", entry.harness, super::super::required_actions::age_label(entry.requested_at, now));
            let mut row = div().debug_selector(move || selector.clone()).flex().flex_col().child(SharedString::from(line))
                .child(crate::components::outline_secondary_text(meta, theme));
            let chat_id = entry.chat_id.clone();
            row = row.child(
                div().id(("ledger-chat", index)).cursor_pointer().text_color(theme.text_muted)
                    .child("Open chat")
                    .on_click(cx.listener(move |_, _, _, cx| cx.emit(DetailsEvent::OpenChat(chat_id.clone())))),
            );
            if let Some(item_id) = &entry.work_item_id
                && let Some(item) = self.snapshot.as_ref().and_then(|snapshot| snapshot.items.iter().find(|item| &item.id == item_id))
            {
                let (title, item_id, space_id) = (item.title.clone(), item_id.clone(), self.space_id.clone());
                let selector = format!("ledger-workitem-{}", entry.id);
                row = row.child(
                    div().id(("ledger-item", index)).debug_selector(move || selector.clone()).cursor_pointer().text_color(theme.text)
                        .child(SharedString::from(format!("Work item: {title}")))
                        .on_click(cx.listener(move |_, _, _, cx| cx.emit(DetailsEvent::OpenItem { space_id: space_id.clone(), item_id: item_id.clone() }))),
                );
            }
            section = section.child(row);
        }
        Some(section)
    }

    /// Open the Approval rules editor with a rule drafted from this row. The
    /// draft is only UI state: nothing is active until the user saves it.
    fn create_rule_from_history(&mut self, report: FrictionReport, cx: &mut Context<Self>) {
        let id = super::super::actions::new_operation_id();
        let rule = match mast_engine::approval_commands::rule_from_history(&report, id) {
            Ok(rule) => rule,
            Err(reason) => {
                cx.emit(DetailsEvent::Notice { text: reason, error: true });
                return;
            }
        };
        let Some(approval) = &report.approval else { return; };
        let prefix = shell_words::join(&rule.argv_prefix);
        let mut note = format!("Drafted from approval history. It matches only `{prefix}`, in the Space root, for Codex only. Rules match the command, not the sandbox permission a request asked for. ");
        let root = self.state.read(cx).space_row(&self.space_id).map(|space| space.path.clone());
        if let Some(root) = root {
            let root = std::path::Path::new(&root);
            let fits = mast_engine::approval_commands::matching_rule_labels(
                &approval.command, mast_proto::work_outline::ApprovalRuleHarness::Codex,
                root, &[root], std::slice::from_ref(&rule),
            ).is_some();
            // For an older row the stored text is the lossy one, so this check would prove nothing.
            if approval.exact {
                note.push_str(if fits { "It would have allowed the original command. " } else { "It would not have matched the original command here. " });
            }
        }
        if !approval.exact {
            note.push_str("This row was recorded before Mast kept exact commands, so check the words above. ");
        }
        note.push_str("To cover more, edit the prefix and clear the command regex. Saving turns the rule on.");
        self.edit_approval_rule(rule, cx);
        self.approval_rule_note = Some(note);
        cx.emit(DetailsEvent::Notice { text: "Rule draft opened in Approval rules above. Review it, then Save.".into(), error: false });
        cx.notify();
    }

    #[cfg(test)]
    pub(crate) fn set_friction_search_for_test(&mut self, text: &str, cx: &mut Context<Self>) {
        self.friction_search_input.update(cx, |input, cx| input.set_text(text.to_owned(), cx));
        cx.notify();
    }

    fn preview_friction_file(&mut self, cx: &mut Context<Self>) {
        let receiver = cx.prompt_for_paths(gpui::PathPromptOptions {
            files: true,
            directories: false,
            multiple: false,
            prompt: Some("Import Markdown friction log".into()),
        });
        cx.spawn(async move |this, cx| {
            let path = match receiver.await {
                Ok(Ok(Some(mut paths))) => paths.pop(),
                _ => None,
            };
            let Some(path) = path else {
                return;
            };
            let loaded = (|| -> Result<(String, String), String> {
                if path
                    .extension()
                    .and_then(|s| s.to_str())
                    .is_none_or(|s| !s.eq_ignore_ascii_case("md"))
                {
                    return Err("Choose a Markdown (.md) file".into());
                }
                let metadata = std::fs::metadata(&path).map_err(|e| e.to_string())?;
                if metadata.len() > 10 * 1024 * 1024 {
                    return Err("File exceeds 10 MB".into());
                }
                let file_name = path
                    .file_name()
                    .and_then(|s| s.to_str())
                    .ok_or("Invalid file name")?
                    .to_owned();
                let markdown = std::fs::read_to_string(&path).map_err(|e| e.to_string())?;
                Ok((file_name, markdown))
            })();
            this.update(cx, |this, cx| match loaded {
                Ok((file_name, markdown)) => {
                    let task = this.state.read(cx).work_outline_actions().import_friction(
                        mast_proto::ImportFrictionParams {
                            space_id: this.space_id.clone(),
                            file_name: file_name.clone(),
                            markdown: markdown.clone(),
                            preview: true,
                        },
                    );
                    cx.spawn(async move |this, cx| {
                        let result = task.await;
                        this.update(cx, |this, cx| {
                            match result {
                                Ok(preview) => {
                                    this.friction.import_preview =
                                        Some((file_name, markdown, preview))
                                }
                                Err(error) => cx.emit(DetailsEvent::Notice {
                                    text: error.message,
                                    error: true,
                                }),
                            }
                            cx.notify();
                        })
                        .ok();
                    })
                    .detach();
                }
                Err(text) => cx.emit(DetailsEvent::Notice { text, error: true }),
            })
            .ok();
        })
        .detach();
    }

    fn import_friction_preview(&mut self, cx: &mut Context<Self>) {
        let Some((file_name, markdown, _)) = self.friction.import_preview.take() else {
            return;
        };
        let task = self.state.read(cx).work_outline_actions().import_friction(
            mast_proto::ImportFrictionParams {
                space_id: self.space_id.clone(),
                file_name,
                markdown,
                preview: false,
            },
        );
        cx.spawn(async move |this, cx| {
            let result = task.await;
            this.update(cx, |this, cx| {
                match result {
                    Ok(result) => {
                        cx.emit(DetailsEvent::Notice {
                            text: format!(
                                "Friction import: {} added, {} merged, {} skipped",
                                result.added,
                                result.merged,
                                result.skipped.len()
                            ),
                            error: false,
                        });
                        this.fetch_friction(cx);
                    }
                    Err(error) => cx.emit(DetailsEvent::Notice {
                        text: error.message,
                        error: true,
                    }),
                }
                cx.notify();
            })
            .ok();
        })
        .detach();
    }

    pub(super) fn render_friction_section(
        &mut self,
        theme: &Theme,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        self.section("friction", "Friction", Vec::new(), false, theme, cx, |this, cx| {
            this.friction_body(theme, cx).into_any_element()
        })
    }

    fn friction_body(&mut self, theme: &Theme, cx: &mut Context<Self>) -> gpui::Div {
        if self.friction.space_id.as_deref() != Some(&self.space_id) {
            let generation = self.friction.generation + 1;
            self.friction = FrictionDetailsState::default();
            self.friction.generation = generation;
            self.friction.space_id = Some(self.space_id.clone());
        }
        if !self.friction.requested {
            self.friction.status = Some(FrictionStatus::Open);
            self.load_friction_settings(cx);
            self.fetch_friction(cx);
        }
        let mut section = crate::components::outline_section("space-friction", theme)
            .child(
                crate::components::outline_action_row(theme).child(
                    crate::work_outline::hints::details_button("friction-import", "Import…", theme)
                        .on_click(cx.listener(|this, _, _, cx| this.preview_friction_file(cx))),
                ),
            );
        if let Some((file_name, _, preview)) = &self.friction.import_preview {
            let mut counts = Vec::new();
            for (label, kind) in [
                ("Bug", FrictionKind::Bug),
                ("Tool failure", FrictionKind::ToolFailure),
                ("Permission", FrictionKind::Permission),
                ("Environment", FrictionKind::Environment),
                ("Workflow", FrictionKind::Workflow),
                ("Docs", FrictionKind::Docs),
            ] {
                let count = preview
                    .entries
                    .iter()
                    .filter(|entry| entry.kind == kind)
                    .count();
                if count > 0 {
                    counts.push(format!("{label}: {count}"));
                }
            }
            let mut box_view = div()
                .debug_selector(|| "friction-import-preview".into())
                .flex()
                .flex_col()
                .gap(px(3.0))
                .child(SharedString::from(format!("Preview: {file_name}")))
                .child(SharedString::from(counts.join(" · ")))
                .child(SharedString::from(format!(
                    "{} entries, {} skipped",
                    preview.entries.len(),
                    preview.skipped.len()
                )));
            for entry in preview.entries.iter().take(10) {
                box_view = box_view.child(SharedString::from(entry.summary.clone()));
            }
            box_view = box_view.child(
                crate::components::outline_action_row(theme)
                    .child(
                        crate::work_outline::hints::details_button("friction-import-confirm", "Import", theme).on_click(
                            cx.listener(|this, _, _, cx| this.import_friction_preview(cx)),
                        ),
                    )
                    .child(
                        crate::work_outline::hints::details_button("friction-import-cancel", "Cancel", theme).on_click(
                            cx.listener(|this, _, _, cx| {
                                this.friction.import_preview = None;
                                cx.notify();
                            }),
                        ),
                    ),
            );
            section = section.child(box_view);
        }
        if let Some(settings) = &self.friction.settings {
            let enabled = settings.all_spaces_read_grants.contains(&self.space_id);
            let capture_enabled = settings.auto_capture;
            section = section.child(
                crate::work_outline::hints::details_button("friction-capture", if capture_enabled { "Auto-capture friction for all Spaces: On" } else { "Auto-capture friction for all Spaces: Off" }, theme)
                    .on_click(cx.listener(move |this, _, _, cx| this.set_friction_capture(!capture_enabled, cx)))
            ).child(
                crate::work_outline::hints::details_button("friction-grant", if enabled { "Read Mast friction from all Spaces: On" } else { "Read Mast friction from all Spaces: Off" }, theme)
                    .debug_selector(|| "friction-grant".into())
                    .on_click(cx.listener(move |this, _, _, cx| this.set_friction_grant(!enabled, cx)))
            ).child(crate::components::outline_secondary_text("Agents in this Space can read friction about Mast itself from every Space. Other friction stays private to its Space.".into(), theme));
            if enabled {
                let mut scope = crate::components::outline_action_row(theme);
                for (index, (label, all_spaces)) in [("This Space", false), ("All Spaces", true)].into_iter().enumerate() {
                    scope = scope.child(crate::work_outline::hints::details_button(("friction-scope", index), label, theme)
                        .debug_selector(move || format!("friction-scope-{label}"))
                        .when(self.friction.all_spaces == all_spaces, |button| button.text_color(theme.text))
                        .on_click(cx.listener(move |this, _, _, cx| {
                            if this.friction.all_spaces != all_spaces { this.friction.all_spaces = all_spaces; this.fetch_friction(cx); cx.notify(); }
                        })));
                }
                section = section.child(scope);
            }
        }
        let mut filters = crate::components::outline_action_row(theme);
        for (index, (label, status)) in [
            ("Open", Some(FrictionStatus::Open)),
            ("Dismissed", Some(FrictionStatus::Dismissed)),
            ("All", None),
        ]
        .into_iter()
        .enumerate()
        {
            let selected = self.friction.status == status;
            filters = filters.child(
                crate::work_outline::hints::details_button(("friction-filter", index), label, theme)
                    .debug_selector({
                        let selector = format!("friction-filter-{label}");
                        move || selector.clone()
                    })
                    .when(selected, |el| el.text_color(theme.text))
                    .on_click(cx.listener(move |this, _, _, cx| {
                        if this.friction.status != status {
                            this.friction.status = status;
                            this.fetch_friction(cx);
                            cx.notify();
                        }
                    })),
            );
        }
        let approvals_only = self.friction.approvals_only;
        filters = filters.child(
            crate::work_outline::hints::details_button("friction-filter-approvals", "Approvals", theme)
                .debug_selector(|| "friction-filter-Approvals".into())
                .when(approvals_only, |el| el.text_color(theme.text))
                .on_click(cx.listener(move |this, _, _, cx| {
                    this.friction.approvals_only = !approvals_only;
                    if !approvals_only { this.fetch_approval_ledger(0, cx); }
                    cx.notify();
                })),
        );
        if let Some(reports) = &self.friction.reports {
            let markdown = friction_markdown(reports);
            filters = filters.child(
                crate::work_outline::hints::details_button("friction-export", "Export Markdown", theme)
                    .debug_selector(|| "friction-export".into())
                    .on_click(cx.listener(move |_, _, _, cx| {
                        cx.write_to_clipboard(gpui::ClipboardItem::new_string(markdown.clone()));
                    })),
            );
        }
        section = section.child(filters);
        let query = self.friction_search_input.read(cx).text().to_owned();
        if approvals_only {
            // The search box leads the Approvals view, so it narrows the
            // request list as well as the rows.
            section = section.child(crate::components::outline_input_frame(&self.friction_search_input, theme));
            if let Some(ledger) = self.approval_ledger_section(&query, theme, cx) {
                section = section.child(ledger);
            }
        }
        if let Some(error) = &self.friction.error {
            return section.child(
                crate::components::outline_secondary_text(format!("Could not load friction: {error}"), theme),
            );
        }
        let Some(reports) = &self.friction.reports else {
            return section.child(
                crate::components::outline_secondary_text("Loading…".into(), theme),
            );
        };
        if reports.is_empty() {
            return section.child(
                crate::components::outline_secondary_text("No friction reported.".into(), theme)
                    .debug_selector(|| "friction-empty".into()),
            );
        }
        // The search box appears with the first reports, so an empty or loading list keeps its height.
        if !approvals_only {
            section = section.child(crate::components::outline_input_frame(&self.friction_search_input, theme));
        }
        let visible: Vec<&FrictionReport> = reports.iter().filter(|report| friction_matches(report, approvals_only, &query)).collect();
        if approvals_only || !query.trim().is_empty() {
            section = section.child(
                crate::components::outline_secondary_text(format!("Showing {} of {}", visible.len(), reports.len()), theme)
                    .debug_selector(|| "friction-shown".into()),
            );
        }
        if visible.is_empty() {
            return section.child(
                crate::components::outline_secondary_text("No reports match.".into(), theme)
                    .debug_selector(|| "friction-no-match".into()),
            );
        }
        for (index, report) in visible.into_iter().enumerate() {
            let id = report.id.clone();
            let selector = format!("friction-row-{id}");
            let expanded = self.friction.expanded.contains(&id);
            let icon = match report.kind {
                FrictionKind::Bug | FrictionKind::ToolFailure => crate::icons::DANGER_TRIANGLE,
                FrictionKind::Permission => crate::icons::CHECK,
                FrictionKind::Environment => crate::icons::FOLDER_WITH_FILES,
                FrictionKind::Workflow => crate::icons::CHECKLIST,
                FrictionKind::Docs => crate::icons::DOCUMENT,
            };
            let age =
                super::super::required_actions::age_label(report.last_seen, chrono::Utc::now());
            let source = match report.provenance.source {
                FrictionSource::Auto => "auto",
                FrictionSource::Agent => "agent",
                FrictionSource::Import => "import",
            };
            let mut row = div()
                .debug_selector(move || selector.clone())
                .flex()
                .flex_col()
                .gap(px(3.0));
            let mut heading = crate::components::outline_friction_heading(index, icon, report.summary.clone(), format!("friction-count-{}-{}", report.id, report.occurrences), report.occurrences, age, theme)
                .on_click(cx.listener(move |this, _, _, cx| {
                    if !this.friction.expanded.remove(&id) {
                        this.friction.expanded.insert(id.clone());
                    }
                    cx.notify();
                }));
            for chip in [
                (!report.provenance.harness.is_empty()).then_some(report.provenance.harness.as_str()),
                report.provenance.model.as_deref(),
                (report.provenance.space_id == self.space_id).then_some(source),
                report.approval.as_ref().map(|approval| outcome_label(approval.answer)),
            ]
            .into_iter()
            .flatten()
            {
                heading = heading.child(
                    crate::components::outline_friction_badge(chip.to_owned(), theme),
                );
            }
            if let Some(space_name) = &report.space_name {
                let selector = format!("friction-space-{}", report.id);
                heading = heading.child(crate::components::outline_friction_badge(space_name.clone(), theme)
                    .debug_selector(move || selector.clone()));
            }
            row = row.child(heading);
            if expanded {
                let selector = format!("friction-details-{}", report.id);
                let mut details = crate::components::outline_friction_details(selector, theme);
                for (label, value) in [
                    ("What happened", Some(report.what_happened.as_str())),
                    ("Workaround", report.workaround.as_deref()),
                    ("Suggestion", report.suggestion.as_deref()),
                ] {
                    if let Some(value) = value {
                        details = details.child(
                            div()
                                .debug_selector({
                                    let selector = format!("friction-detail-{}-{label}", report.id);
                                    move || selector.clone()
                                })
                                .child(SharedString::from(format!("{label}: {value}"))),
                        );
                    }
                }
                if let Some(approval) = &report.approval {
                    let answer = outcome_label(approval.answer);
                    details = details.child(
                        div()
                            .debug_selector({
                                let selector = format!("friction-approval-{}", report.id);
                                move || selector.clone()
                            })
                            .child(SharedString::from(format!(
                                "Approval: {} · {} · {answer}",
                                approval.command, approval.why
                            ))),
                    );
                }
                let mut rule_control = None;
                if report.kind == FrictionKind::Permission && report.approval.is_some() && report.provenance.space_id == self.space_id {
                    match mast_engine::approval_commands::rule_from_history(report, String::new()) {
                        Ok(_) => {
                            let report = report.clone();
                            rule_control = Some(
                                crate::work_outline::hints::details_button(("friction-rule", index), "Create rule…", theme)
                                    .debug_selector({
                                        let selector = format!("friction-rule-{}", report.id);
                                        move || selector.clone()
                                    })
                                    .on_click(cx.listener(move |this, _, _, cx| this.create_rule_from_history(report.clone(), cx))),
                            );
                        }
                        Err(reason) => {
                            let selector = format!("friction-rule-refused-{}", report.id);
                            details = details.child(
                                div()
                                    .debug_selector(move || selector.clone())
                                    .text_color(theme.text_muted)
                                    .child(SharedString::from(format!("No rule offered: {reason}"))),
                            );
                        }
                    }
                }
                if report.provenance.space_id == self.space_id
                    && let Some(item_id) = &report.provenance.work_item_id
                    && let Some(item) = self.snapshot.as_ref().and_then(|snapshot| snapshot.items.iter().find(|item| &item.id == item_id))
                {
                    let title = item.title.clone();
                    let item_id = item_id.clone();
                    let space_id = self.space_id.clone();
                    let selector = format!("friction-workitem-{}", report.id);
                    details = details.child(
                        div()
                            .id(("friction-workitem", index))
                            .debug_selector(move || selector.clone())
                            .cursor_pointer()
                            .text_color(theme.text)
                            .child(SharedString::from(format!("First seen in: {title}")))
                            .on_click(cx.listener(move |_, _, _, cx| {
                                cx.emit(DetailsEvent::OpenItem { space_id: space_id.clone(), item_id: item_id.clone() })
                            })),
                    );
                }
                let fingerprint = report.fingerprint.clone();
                let report_id = report.id.clone();
                let picker_open = report.provenance.space_id == self.space_id && self.friction.picker.as_deref() == Some(report.id.as_str());
                let create = crate::work_outline::hints::details_button(("friction-create", index), "Create bug", theme)
                    .debug_selector({
                        let selector = format!("friction-create-{}", report.id);
                        move || selector.clone()
                    })
                    .on_click(cx.listener(move |this, _, _, cx| {
                        this.friction.picker =
                            if this.friction.picker.as_deref() == Some(&report_id) {
                                None
                            } else {
                                Some(report_id.clone())
                            };
                        cx.notify();
                    }));
                if let Some(item_id) = &report.promoted_item_id {
                    let title = self
                        .snapshot
                        .as_ref()
                        .and_then(|snapshot| snapshot.items.iter().find(|item| &item.id == item_id))
                        .map(|item| item.title.clone())
                        .unwrap_or_else(|| report.summary.clone());
                    let item_id = item_id.clone();
                    let space_id = self.space_id.clone();
                    details = details.child(
                        div()
                            .id(("friction-item", index))
                            .cursor_pointer()
                            .text_color(theme.text)
                            .child(SharedString::from(format!("→ {title}")))
                            .on_click(cx.listener(move |_, _, _, cx| {
                                cx.emit(DetailsEvent::OpenItem {
                                    space_id: space_id.clone(),
                                    item_id: item_id.clone(),
                                })
                            })),
                    );
                } else if picker_open && let Some(snapshot) = &self.snapshot {
                    let last = crate::settings::current(cx)
                        .friction_destination_by_space_id
                        .get(&self.space_id)
                        .cloned();
                    let mut choices: Vec<_> = snapshot
                        .items
                        .iter()
                        .filter(|item| item.archived_at.is_none())
                        .collect();
                    choices.sort_by_key(|item| last.as_deref() != Some(item.id.as_str()));
                    for (choice_index, item) in choices.into_iter().enumerate() {
                        let parent_item_id = item.id.clone();
                        let fingerprint = report.fingerprint.clone();
                        let report_id = report.id.clone();
                        details = details.child(
                            div()
                                .id(("friction-parent", index * 10000 + choice_index))
                                .debug_selector({
                                    let selector = format!("friction-parent-{}", item.id);
                                    move || selector.clone()
                                })
                                .cursor_pointer()
                                .text_color(theme.text)
                                .child(SharedString::from(item.title.clone()))
                                .on_click(cx.listener(move |this, _, _, cx| {
                                    let task = this
                                        .state
                                        .read(cx)
                                        .work_outline_actions()
                                        .promote_friction_to_item(
                                            mast_proto::PromoteFrictionToItemParams {
                                                space_id: this.space_id.clone(),
                                                fingerprint: fingerprint.clone(),
                                                parent_item_id: parent_item_id.clone(),
                                            },
                                        );
                                    let report_id = report_id.clone();
                                    let parent_item_id = parent_item_id.clone();
                                    let space_id = this.space_id.clone();
                                    cx.spawn(async move |this, cx| {
                                        let result = task.await;
                                        this.update(cx, |this, cx| {
                                            match result {
                                                Ok(result) => {
                                                    crate::settings::update(
                                                        crate::settings::SavePolicy::Debounced,
                                                        cx,
                                                        |settings| {
                                                            settings
                                                                .friction_destination_by_space_id
                                                                .insert(space_id, parent_item_id);
                                                        },
                                                    );
                                                    if let Some(report) =
                                                        this.friction.reports.as_mut().and_then(
                                                            |reports| {
                                                                reports.iter_mut().find(|report| {
                                                                    report.id == report_id
                                                                })
                                                            },
                                                        )
                                                    {
                                                        report.promoted_item_id =
                                                            Some(result.work_item_id);
                                                    }
                                                    this.friction.picker = None;
                                                }
                                                Err(error) => cx.emit(DetailsEvent::Notice {
                                                    text: error.message,
                                                    error: true,
                                                }),
                                            }
                                            cx.notify();
                                        })
                                        .ok();
                                    })
                                    .detach();
                                })),
                        );
                    }
                }
                let dismiss = crate::work_outline::hints::details_button(("friction-dismiss", index), "Dismiss", theme)
                    .debug_selector({
                        let selector = format!("friction-dismiss-{}", report.id);
                        move || selector.clone()
                    })
                    .on_click(cx.listener(move |this, _, _, cx| {
                        let task = this
                            .state
                            .read(cx)
                            .work_outline_actions()
                            .set_friction_status(mast_proto::SetFrictionStatusParams {
                                space_id: this.space_id.clone(),
                                fingerprint: fingerprint.clone(),
                                status: FrictionStatus::Dismissed,
                            });
                        cx.spawn(async move |this, cx| {
                            let result = task.await;
                            this.update(cx, |this, cx| match result {
                                Ok(_) => this.fetch_friction(cx),
                                Err(error) => cx.emit(DetailsEvent::Notice {
                                    text: error.message,
                                    error: true,
                                }),
                            })
                            .ok();
                        })
                        .detach();
                    }));
                let fingerprint = report.fingerprint.clone();
                let suggestion = report
                    .suggestion
                    .as_deref()
                    .is_some_and(|value| !value.trim().is_empty());
                let propose =
                    crate::work_outline::hints::details_button(("friction-propose", index), "Propose instruction", theme)
                        .debug_selector({
                            let selector = format!("friction-propose-{}", report.id);
                            move || selector.clone()
                        })
                        .when(suggestion, |button| {
                            button.on_click(cx.listener(move |this, _, _, cx| {
                                let task = this
                                    .state
                                    .read(cx)
                                    .work_outline_actions()
                                    .propose_friction_instruction(
                                        mast_proto::ProposeFrictionInstructionParams {
                                            space_id: this.space_id.clone(),
                                            fingerprint: fingerprint.clone(),
                                        },
                                    );
                                cx.spawn(async move |this, cx| {
                                    let result = task.await;
                                    this.update(cx, |_, cx| {
                                        cx.emit(match result {
                                            Ok(_) => DetailsEvent::Notice {
                                                text: "Proposal created, review it in Proposals"
                                                    .into(),
                                                error: false,
                                            },
                                            Err(error) => DetailsEvent::Notice {
                                                text: error.message,
                                                error: true,
                                            },
                                        })
                                    })
                                    .ok();
                                })
                                .detach();
                            }))
                        })
                        .when(!suggestion, |button| {
                            button.opacity(0.5).tooltip(|_, cx| {
                                cx.new(|_| crate::work_outline::chips::TextTooltip("No suggestion to propose".into()))
                                    .into()
                            })
                        });
                if report.provenance.space_id == self.space_id { details = details.child(
                    div()
                        .flex()
                        .gap(px(6.0))
                        .when_some(rule_control, |row, button| row.child(button))
                        .child(create)
                        .child(propose)
                        .child(dismiss),
                ); }
                if let Some(file_name) = &report.provenance.file_name {
                    details =
                        details.child(SharedString::from(format!("Imported from {file_name}")));
                } else if report.provenance.space_id == self.space_id {
                    let chat_id = report.provenance.chat_id.clone();
                    details = details.child(
                        div()
                            .id(("friction-chat", index))
                            .cursor_pointer()
                            .text_color(theme.text)
                            .child("Open provenance chat")
                            .on_click(cx.listener(move |_, _, _, cx| {
                                cx.emit(DetailsEvent::OpenChat(chat_id.clone()))
                            })),
                    );
                }
                row = row.child(details);
            }
            section = section.child(row);
        }
        section
    }
}
