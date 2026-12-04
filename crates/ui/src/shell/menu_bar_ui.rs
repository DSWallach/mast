//! The macOS menu bar item's Shell side: gathers the inputs for
//! `menu_bar::build_menu`, pushes a changed menu to AppKit, refreshes account
//! usage when the menu opens, and runs the clicks that need the Shell.
//!
//! It piggybacks on the status light's signals (state changes and the 1 s
//! heartbeat); the only network traffic is one usage probe per account list
//! at most every 60 s, started at startup, when the menu opens and every five
//! minutes (the engine's own cache is the same 60 s, and tokens are never
//! refreshed).
use super::*;

use crate::menu_bar::{self, MenuAction, MenuEvent, MenuInput};

/// The menu is rebuilt at most this often from state-change signals.
const CHECK_EVERY: std::time::Duration = std::time::Duration::from_millis(900);

#[derive(Default)]
pub(super) struct MenuBarUi {
    /// What AppKit currently shows; `None` while the item is hidden.
    last: Option<menu_bar::MenuView>,
    checked_at: Option<std::time::Instant>,
    /// `None` until the first probe answers.
    pub(super) usage: Option<Vec<menu_bar::UsageAccount>>,
    /// Bumped whenever `usage` changes, so derived views know to refresh.
    pub(super) usage_revision: u64,
    pub(super) last_accounts_snapshot: Option<mast_proto::AgentAccountsSnapshot>,
    /// Why the last probe failed outright; shown only while there is no data.
    usage_error: Option<menu_bar::StaleReason>,
    /// Each login's last complete sample, shown stale when a refresh fails.
    last_good: menu_bar::LastGoodUsage,
    schedule: menu_bar::UsageSchedule,
    task: Option<gpui::Task<()>>,
}

impl Shell {
    /// Keep the menu bar item in step with the app. Cheap when nothing
    /// changed: the view is compared and AppKit is only touched on a change.
    pub(super) fn sync_menu_bar(&mut self, force: bool, cx: &mut Context<Self>) {
        let now = std::time::Instant::now();
        let due = force
            || self
                .menu_bar
                .checked_at
                .is_none_or(|at| now.duration_since(at) >= CHECK_EVERY);
        if due {
            self.menu_bar.checked_at = Some(now);
            // Startup (once the engine answers) and the periodic refresh ride the
            // heartbeat; the schedule says when a probe is actually due.
            self.request_usage(menu_bar::UsageTrigger::Tick, cx);
        }
        if !self.settings.show_menu_bar_item {
            if self.menu_bar.last.take().is_some() {
                menu_bar::apply(None);
            }
            return;
        }
        if !due {
            return;
        }
        let utc_now = Utc::now();
        let light = crate::status_light::summarize_state(self.state.read(cx), utc_now).light;
        let snapshot = self.running_snapshot(cx);
        let interrupted = self.interrupted_block(cx);
        let usage = match (&self.menu_bar.usage, &self.menu_bar.usage_error) {
            (Some(accounts), _) => menu_bar::UsageView::Accounts(accounts),
            (None, Some(reason)) => menu_bar::UsageView::Failed(*reason),
            (None, None) => menu_bar::UsageView::Loading,
        };
        let mut view = menu_bar::build_usage_menu(
            &MenuInput {
                snapshot: &snapshot,
                interrupted: interrupted.as_ref(),
                usage,
                pending: self.pending_build(),
                light,
                now: utc_now,
            },
            self.settings.menu_bar_needs_you,
            &chrono::Local,
        );
        if self.settings.menu_bar_needs_you {
            let (requests, proposals, directives) = {
                use crate::work_outline::required_actions::{self, NeedsGroup, ProposalReviewTarget};
                use mast_proto::UserActionPriority;

                let state = self.state.read(cx);
                let mut requests = Vec::new();
                let mut proposals = Vec::new();
                let mut directive_cards = Vec::new();
                for space in &state.spaces {
                    let load = state.work_outline(&space.id);
                    let Some(snapshot) = load.snapshot() else {
                        continue;
                    };
                    directive_cards.extend(
                        crate::work_outline::directive_routes::project_cards(&space.id, snapshot),
                    );
                    for request in snapshot
                        .user_action_requests
                        .iter()
                        .filter(|request| request.is_open() && !request.deduped)
                    {
                        let Some(item) = snapshot
                            .item(&request.work_item_id)
                            .filter(|item| item.archived_at.is_none())
                        else {
                            continue;
                        };
                        let chat = state
                            .chats
                            .iter()
                            .find(|chat| chat.id == request.chat_id)
                            .and_then(|chat| chat.title.as_deref())
                            .filter(|title| !title.trim().is_empty());
                        let origin = chat.map_or_else(
                            || item.title.clone(),
                            |title| format!("{title} / {}", item.title),
                        );
                        let actions = menu_bar::request_actions(
                            request.effective_kind(),
                            &request.options,
                            request.origin_chat_available && !request.chat_id.is_empty(),
                        );
                        requests.push(menu_bar::RequestPreview {
                            space_id: space.id.clone(),
                            request_id: request.id.clone(),
                            group: match request.priority {
                                Some(UserActionPriority::Blocking) => NeedsGroup::Blocking,
                                Some(UserActionPriority::Normal) => NeedsGroup::ReadyToMerge,
                                Some(UserActionPriority::Fyi) => NeedsGroup::Fyi,
                                None => NeedsGroup::of(request.effective_kind(), None),
                            },
                            kind: request.effective_kind(),
                            text: request.text.clone(),
                            origin,
                            created_at: request.created_at,
                            actions,
                        });
                    }
                    for proposal in snapshot
                        .instruction_proposals
                        .iter()
                        .filter(|proposal| required_actions::is_pending(proposal))
                    {
                        let target = required_actions::proposal_review_target(snapshot, proposal);
                        let origin = match &target {
                            ProposalReviewTarget::Item(item) => {
                                format!("{} / {}", space.display_name(), item.title)
                            }
                            ProposalReviewTarget::SpaceRoot => space.display_name().to_string(),
                            ProposalReviewTarget::MissingItem => {
                                format!("{} / Unknown item", space.display_name())
                            }
                        };
                        proposals.push(menu_bar::ProposalPreview {
                            space_id: space.id.clone(),
                            item_id: target.item_id().to_owned(),
                            text: if proposal.action == mast_proto::ProposalAction::Remove {
                                proposal.base_text.clone().unwrap_or_default()
                            } else {
                                proposal.text.clone()
                            },
                            origin,
                            created_at: proposal.created_at,
                        });
                    }
                }
                let directives = crate::work_outline::directive_routes::DirectiveSummary::of(&directive_cards);
                (requests, proposals, directives)
            };
            menu_bar::insert_requests(&mut view, requests, proposals, utc_now);
            // R20 route 3: the directive count, the same words as the header chip.
            menu_bar::insert_directives_line(&mut view, directives.menu_line(utc_now.timestamp_millis()));
        }
        if self.menu_bar.last.as_ref() != Some(&view) {
            menu_bar::apply(Some(&view));
            self.menu_bar.last = Some(view);
        }
    }

    /// Probe usage for the Default logins and the managed accounts when the
    /// schedule says so. The engine serves its 60 s cache, never refreshes a
    /// token, and a forced list is the only call that reaches the providers.
    fn request_usage(&mut self, trigger: menu_bar::UsageTrigger, cx: &mut Context<Self>) {
        let now = std::time::Instant::now();
        if !self.menu_bar.schedule.due(now, trigger) {
            return;
        }
        let rpc = self.state.read(cx).accounts_rpc(None);
        // Under test only a scripted answer counts: shell tests that drive a
        // fake engine must not see unrelated account requests on its wire.
        #[cfg(test)]
        if !rpc.is_scripted() {
            return;
        }
        if !rpc.is_connected() {
            // Startup before the engine is up: not an attempt, try next tick.
            return;
        }
        tracing::debug!(target: "usage", ?trigger, "requesting account usage");
        self.menu_bar.schedule.begin();
        self.menu_bar.task = Some(cx.spawn(async move |this, cx| {
            // The global list first: a forced list clears the engine's whole
            // usage cache, and the managed list then refills its own entries.
            let global = rpc
                .call(
                    methods::LIST_AGENT_ACCOUNTS,
                    serde_json::json!({ "forceUsage": true }),
                )
                .await
                .and_then(|value| {
                    serde_json::from_value::<mast_proto::AgentAccountsSnapshot>(value)
                        .map_err(|err| err.to_string())
                });
            let managed = rpc
                .call(
                    methods::LIST_MANAGED_ACCOUNTS,
                    crate::managed_accounts::list_params(true),
                )
                .await
                .and_then(|value| {
                    serde_json::from_value::<mast_proto::ManagedAccountsSnapshot>(value)
                        .map_err(|err| err.to_string())
                });
            // The hard caps marked on the bars. A device that cannot answer
            // leaves the bars unmarked rather than failing the usage list.
            let caps = rpc
                .call(methods::GET_QUOTA_SETTINGS, serde_json::json!({}))
                .await
                .map_err(|error| error.to_string())
                .and_then(|value| {
                    serde_json::from_value::<mast_engine::quota_settings::QuotaSettings>(value)
                        .map_err(|error| error.to_string())
                })
                .inspect_err(|error| {
                    tracing::debug!(target: "usage", %error, "quota settings for the menu bar unavailable");
                })
                .ok();
            this.update(cx, |shell, cx| {
                shell.finish_usage(global, managed, caps, cx);
            })
            .ok();
        }));
    }

    fn finish_usage(
        &mut self,
        global: Result<mast_proto::AgentAccountsSnapshot, String>,
        managed: Result<mast_proto::ManagedAccountsSnapshot, String>,
        caps: Option<mast_engine::quota_settings::QuotaSettings>,
        cx: &mut Context<Self>,
    ) {
        self.menu_bar.task = None;
        let ok = global.is_ok() || managed.is_ok();
        self.menu_bar
            .schedule
            .finish(std::time::Instant::now(), ok);
        for error in [global.as_ref().err(), managed.as_ref().err()].into_iter().flatten() {
            tracing::debug!(target: "usage", %error, "account list for usage failed");
        }
        if ok {
            self.menu_bar.usage_error = None;
            if let Ok(global_snap) = &global {
                self.menu_bar.last_accounts_snapshot = Some(global_snap.clone());
            }
            let effective_cap = |harness| {
                let key = crate::settings::quota_caps::provider_key(harness)?;
                caps.as_ref()
                    .map(|settings| settings.effective_cap_for(key))
            };
            let fresh = menu_bar::usage_accounts_with_caps(
                global.as_ref().ok(),
                managed.as_ref().ok(),
                &effective_cap,
            );
            // One list failing keeps that list's rows, marked stale.
            let failed = global.as_ref().err().map(|e| (true, e))
                .or(managed.as_ref().err().map(|e| (false, e)));
            let carried = failed
                .and_then(|(default_login, _)| {
                    self.menu_bar.usage.as_ref().map(|shown| {
                        shown
                            .iter()
                            .filter(|row| row.default_login == default_login)
                            .cloned()
                            .collect()
                    })
                })
                .unwrap_or_default();
            let reason = failed.map_or(menu_bar::StaleReason::RefreshFailed, |(_, error)| {
                menu_bar::StaleReason::of_error(error)
            });
            self.menu_bar.usage = Some(self.menu_bar.last_good.apply(
                fresh,
                carried,
                reason,
                Utc::now(),
            ));
            self.menu_bar.usage_revision += 1;
        } else {
            // Keep what was shown, marked stale; with nothing shown, say why.
            let error = global.err().or(managed.err()).unwrap_or_default();
            let reason = menu_bar::StaleReason::of_error(&error);
            if let Some(shown) = self.menu_bar.usage.as_mut() {
                self.menu_bar.last_good.failed(shown, reason, Utc::now());
                self.menu_bar.usage_revision += 1;
            }
            self.menu_bar.usage_error = Some(reason);
        }
        self.sync_menu_bar(true, cx);
        self.check_quota_and_override(cx);
    }

    /// Clicks that need the Shell (the rest are handled at the App level).
    pub(crate) fn handle_menu_bar_event(&mut self, event: MenuEvent, cx: &mut Context<Self>) {
        match event {
            MenuEvent::WillOpen => {
                self.request_usage(menu_bar::UsageTrigger::MenuOpen, cx);
                self.sync_menu_bar(true, cx);
            }
            MenuEvent::Action(MenuAction::OpenRequest { space_id: _, request_id }) => {
                if !matches!(self.route, Route::Overview) { self.open_overview(cx); }
                let page = self.ensure_overview_page(cx);
                page.update(cx, |overview, cx| overview.open_required_action(request_id, cx));
            }
            MenuEvent::Action(MenuAction::OpenInstructionProposals { space_id, item_id }) => {
                self.open_work_item_proposals(space_id, item_id, cx);
            }
            MenuEvent::Action(MenuAction::DecideRequest { space_id: _, request_id, decision }) => {
                if !matches!(self.route, Route::Overview) { self.open_overview(cx); }
                let page = self.ensure_overview_page(cx);
                page.update(cx, |overview, cx| overview.decide_required_action(request_id, decision, cx));
            }
            MenuEvent::Action(MenuAction::RestartWhenIdle) => {
                if self.pending_build().is_some() {
                    self.arm_restart_when_idle(cx);
                    self.sync_menu_bar(true, cx);
                }
            }
            MenuEvent::Action(MenuAction::DismissAllRequests(request_ids)) => {
                if !matches!(self.route, Route::Overview) { self.open_overview(cx); }
                let page = self.ensure_overview_page(cx);
                page.update(cx, |overview, cx| overview.dismiss_required_actions(request_ids, cx));
            }
            MenuEvent::Action(MenuAction::ResumeAll(chat_ids)) => {
                self.handle_interrupted(chat_ids, true, cx);
                self.sync_menu_bar(true, cx);
            }
            MenuEvent::Action(_) => {}
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::{Arc, Mutex};
    use std::time::{Duration, Instant};

    use mast_proto::{
        AgentAccount, AgentAccountsSnapshot, AgentUsageWindow, HarnessId, ManagedAccount,
        ManagedAccountsSnapshot, WorkspaceScope,
    };

    use crate::menu_bar::{Item, UsageTrigger};

    type Calls = Arc<Mutex<Vec<String>>>;

    fn test_shell<'a>(
        cx: &'a mut gpui::TestAppContext,
        dir: &std::path::Path,
    ) -> (Entity<Shell>, &'a mut gpui::VisualTestContext) {
        cx.update(|cx| {
            gpui_base::init(cx);
            cx.set_global(Theme::default());
            crate::app_menus::init(cx);
        });
        let data_dir = dir.to_path_buf();
        cx.add_window_view(move |_, cx| {
            let state = cx.new(|_| AppState::new());
            state.update(cx, |state, _| {
                state.connection = crate::state::ConnectionStatus::Ready;
                state.workspace_scope = Some(WorkspaceScope::Local);
                state.auth = Some(mast_proto::AuthState::SignedOut);
            });
            Shell::new(
                state,
                EngineBootConfig {
                    data_dir: data_dir.clone(),
                    ipc_port: 0,
                    edge_url: "http://127.0.0.1:1".into(),
                    edge_token: None,
                    org_id: None,
                    workos_client_id: None,
                    default_harness: mast_proto::HarnessId::Mock,
                },
                cx,
            )
        })
    }

    fn global() -> serde_json::Value {
        serde_json::to_value(AgentAccountsSnapshot {
            accounts: vec![AgentAccount {
                id: "live".into(),
                harness: HarnessId::ClaudeCode,
                email: None,
                plan_label: None,
                active: true,
                usage_windows: vec![AgentUsageWindow {
                    label: "Session".into(),
                    used_fraction: 0.28,
                    resets_at: None,
                }],
                display_name: None,
                organization: None,
                auth_kind: None,
                switchable: true,
                saved_at: None,
                promoted: false,
            }],
            warnings: vec![],
        })
        .unwrap()
    }

    fn managed() -> serde_json::Value {
        serde_json::to_value(ManagedAccountsSnapshot {
            accounts: vec![ManagedAccount {
                id: "m1".into(),
                harness: HarnessId::Codex,
                label: "me@x.com".into(),
                email: None,
                signed_in: true,
                plan_label: None,
                usage_windows: vec![],
                usage_note: Some("token expired \u{2014} start a chat on this account to refresh it".into()),
            }],
            ..Default::default()
        })
        .unwrap()
    }

    /// The saved quota settings: the default caps, Claude Code held to 70%.
    fn quota_settings() -> serde_json::Value {
        let mut settings = mast_engine::quota_settings::QuotaSettings::default();
        settings.provider_hard_caps.insert("claude-code".into(), 0.7);
        serde_json::to_value(settings).unwrap()
    }

    /// Answer the two usage lists and the quota settings; `fail` makes every call an error.
    fn script(
        shell: &Entity<Shell>,
        cx: &mut gpui::VisualTestContext,
        fail: Arc<Mutex<bool>>,
    ) -> Calls {
        let calls: Calls = Arc::default();
        let seen = calls.clone();
        shell.update(cx, |shell, cx| {
            shell.state.update(cx, |state, _| {
                state.accounts_rpc_override = Some(Arc::new(move |method, params| {
                    seen.lock().unwrap().push(format!(
                        "{method} force={}",
                        params["forceUsage"].as_bool().unwrap_or(false)
                    ));
                    if *fail.lock().unwrap() {
                        return Err("boom".to_string());
                    }
                    match method {
                        mast_rpc::methods::LIST_AGENT_ACCOUNTS => Ok(global()),
                        mast_rpc::methods::LIST_MANAGED_ACCOUNTS => Ok(managed()),
                        mast_rpc::methods::GET_QUOTA_SETTINGS => Ok(quota_settings()),
                        other => Err(format!("unexpected {other}")),
                    }
                }));
            });
        });
        calls
    }

    fn lines(shell: &Entity<Shell>, cx: &mut gpui::VisualTestContext) -> Vec<String> {
        shell.read_with(cx, |shell, _| {
            shell
                .menu_bar
                .last
                .as_ref()
                .map(|view| {
                    view.items
                        .iter()
                        .filter_map(|item| match item {
                            Item::Line { text, .. } => Some(text.text.clone()),
                            Item::Section(text) | Item::Title(text) => Some(text.clone()),
                            _ => None,
                        })
                        .collect()
                })
                .unwrap_or_default()
        })
    }

    fn age_last_probe(shell: &Entity<Shell>, cx: &mut gpui::VisualTestContext, secs: u64) {
        shell.update(cx, |shell, _| {
            shell.menu_bar.schedule.begin();
            shell
                .menu_bar
                .schedule
                .finish(Instant::now() - Duration::from_secs(secs), true);
        });
    }

    #[gpui::test]
    fn pending_instruction_proposal_appears_in_requests_and_routes_to_space_root(
        cx: &mut gpui::TestAppContext,
    ) {
        use crate::work_outline::required_actions::fixture;

        let dir = tempfile::tempdir().unwrap();
        let (shell, cx) = test_shell(cx, dir.path());
        shell.update(cx, |shell, cx| {
            shell.settings.show_menu_bar_item = true;
            shell.settings.menu_bar_needs_you = true;
            shell.state.update(cx, |state, _| {
                state.spaces.push(
                    serde_json::from_value(serde_json::json!({
                        "id": "s1",
                        "deviceId": "d",
                        "path": "/work/alpha",
                        "createdAt": "2026-01-01T00:00:00Z"
                    }))
                    .unwrap(),
                );
                let mut snapshot = fixture::snapshot("s1");
                snapshot.user_action_requests.clear();
                snapshot
                    .instruction_proposals
                    .retain(|proposal| proposal.id == fixture::P_API);
                snapshot.instruction_proposals.push(fixture::proposal(
                    "pending",
                    "s1",
                    Some("missing-item"),
                    "worker",
                    "Keep the build log",
                ));
                state.set_work_outline_for_test(snapshot);
            });
            shell.sync_menu_bar(true, cx);
        });

        assert!(lines(&shell, cx).iter().any(|line| line == "Requests · 1"));
        shell.read_with(cx, |shell, _| {
            let items = &shell.menu_bar.last.as_ref().unwrap().items;
            assert!(items.iter().any(|item| matches!(
                item,
                Item::Action {
                    action: MenuAction::OpenInstructionProposals { space_id, item_id },
                    label,
                } if space_id == "s1" && item_id.is_empty()
                    && label.starts_with("Review instruction proposal · Keep the build log")
            )));
            assert!(!items.iter().any(|item| matches!(
                item,
                Item::Action {
                    action: MenuAction::DismissAllRequests(_),
                    ..
                }
            )));
        });
    }

    #[gpui::test]
    fn nothing_is_requested_until_an_engine_can_answer(cx: &mut gpui::TestAppContext) {
        let dir = tempfile::tempdir().unwrap();
        let (shell, cx) = test_shell(cx, dir.path());
        shell.update(cx, |shell, cx| shell.sync_menu_bar(true, cx));
        cx.run_until_parked();
        shell.read_with(cx, |shell, _| {
            assert!(shell.menu_bar.usage.is_none() && shell.menu_bar.usage_error.is_none());
            assert!(
                shell.menu_bar.schedule.due(Instant::now(), UsageTrigger::Tick),
                "the startup probe is still owed, not burnt on a missing engine"
            );
        });
        assert!(lines(&shell, cx).contains(&"Loading\u{2026}".to_string()));
    }

    #[gpui::test]
    fn the_menu_marks_each_providers_saved_hard_cap(cx: &mut gpui::TestAppContext) {
        let dir = tempfile::tempdir().unwrap();
        let (shell, cx) = test_shell(cx, dir.path());
        script(&shell, cx, Arc::default());
        shell.update(cx, |shell, cx| shell.sync_menu_bar(true, cx));
        cx.run_until_parked();
        let lines = lines(&shell, cx);
        // Claude Code's own 70% cap, as saved on the device, not the 85% default.
        assert!(
            lines.iter().any(|l| l.starts_with("5h  ") && l.contains('\u{2503}') && l.contains("28%  cap 70%")),
            "{lines:?}"
        );
    }

    #[gpui::test]
    fn the_menu_marks_a_lower_pinned_freeze_cap(cx: &mut gpui::TestAppContext) {
        use mast_engine::quota_settings::QuotaSettings;
        use mast_proto::ProviderQuotaPolicy;

        let dir = tempfile::tempdir().unwrap();
        let (shell, cx) = test_shell(cx, dir.path());
        let mut caps = QuotaSettings {
            policy: ProviderQuotaPolicy::PinnedFreeze,
            freeze_cap: 0.82,
            ..QuotaSettings::default()
        };
        caps.provider_hard_caps.insert("claude-code".into(), 0.90);
        shell.update(cx, |shell, cx| {
            shell.finish_usage(
                Ok(serde_json::from_value(global()).unwrap()),
                Ok(serde_json::from_value(managed()).unwrap()),
                Some(caps),
                cx,
            );
        });
        let lines = lines(&shell, cx);
        assert!(
            lines.iter().any(|line| line.contains("28%  cap 82%")),
            "{lines:?}"
        );
    }

    #[gpui::test]
    fn the_menu_leaves_bars_unmarked_when_the_caps_cannot_be_read(cx: &mut gpui::TestAppContext) {
        let dir = tempfile::tempdir().unwrap();
        let (shell, cx) = test_shell(cx, dir.path());
        shell.update(cx, |shell, cx| {
            shell.state.update(cx, |state, _| {
                state.accounts_rpc_override = Some(Arc::new(|method, _| match method {
                    mast_rpc::methods::LIST_AGENT_ACCOUNTS => Ok(global()),
                    mast_rpc::methods::LIST_MANAGED_ACCOUNTS => Ok(managed()),
                    other => Err(format!("unexpected {other}")),
                }));
            });
        });
        shell.update(cx, |shell, cx| shell.sync_menu_bar(true, cx));
        cx.run_until_parked();
        let lines = lines(&shell, cx);
        assert!(lines.iter().any(|l| l.starts_with("5h  ") && l.contains("28%")), "{lines:?}");
        assert!(lines.iter().all(|l| !l.contains('\u{2503}') && !l.contains("cap ")), "{lines:?}");
    }

    #[gpui::test]
    fn the_first_heartbeat_with_an_engine_requests_usage_for_every_account_kind(
        cx: &mut gpui::TestAppContext,
    ) {
        let dir = tempfile::tempdir().unwrap();
        let (shell, cx) = test_shell(cx, dir.path());
        let calls = script(&shell, cx, Arc::default());
        shell.update(cx, |shell, cx| shell.sync_menu_bar(true, cx));
        cx.run_until_parked();
        let seen = calls.lock().unwrap().clone();
        assert_eq!(
            seen,
            [
                "ListAgentAccounts force=true",
                "ListManagedAccounts force=true",
                "GetQuotaSettings force=false"
            ],
            "Default logins and managed accounts, both forced, then the caps"
        );
        let lines = lines(&shell, cx);
        assert!(lines.iter().any(|l| l == "Default \u{b7} Claude Code"), "{lines:?}");
        assert!(lines.iter().any(|l| l.starts_with("5h  ") && l.contains("28%")), "{lines:?}");
        assert!(
            lines.iter().any(|l| l == "usage unavailable \u{2014} token expired \u{2014} start a chat on this account to refresh it"),
            "{lines:?}"
        );
        // Another heartbeat right away asks for nothing more (three calls so far).
        shell.update(cx, |shell, cx| shell.sync_menu_bar(true, cx));
        cx.run_until_parked();
        assert_eq!(calls.lock().unwrap().len(), 3);
    }

    #[gpui::test]
    fn the_periodic_refresh_and_a_menu_open_follow_the_schedule(cx: &mut gpui::TestAppContext) {
        let dir = tempfile::tempdir().unwrap();
        let (shell, cx) = test_shell(cx, dir.path());
        let calls = script(&shell, cx, Arc::default());
        shell.update(cx, |shell, cx| shell.sync_menu_bar(true, cx));
        cx.run_until_parked();
        assert_eq!(calls.lock().unwrap().len(), 3);

        // Opening the menu inside the 60 s cache window does nothing...
        shell.update(cx, |shell, cx| shell.handle_menu_bar_event(MenuEvent::WillOpen, cx));
        cx.run_until_parked();
        assert_eq!(calls.lock().unwrap().len(), 3);
        // ...and after a minute it refreshes,
        age_last_probe(&shell, cx, menu_bar::USAGE_STALE_SECS + 1);
        shell.update(cx, |shell, cx| shell.handle_menu_bar_event(MenuEvent::WillOpen, cx));
        cx.run_until_parked();
        assert_eq!(calls.lock().unwrap().len(), 6);

        // while the heartbeat alone waits for the five-minute period.
        age_last_probe(&shell, cx, menu_bar::USAGE_STALE_SECS + 1);
        shell.update(cx, |shell, cx| shell.sync_menu_bar(true, cx));
        cx.run_until_parked();
        assert_eq!(calls.lock().unwrap().len(), 6);
        age_last_probe(&shell, cx, menu_bar::USAGE_PERIODIC_SECS + 1);
        shell.update(cx, |shell, cx| shell.sync_menu_bar(true, cx));
        cx.run_until_parked();
        assert_eq!(calls.lock().unwrap().len(), 9);
    }

    #[gpui::test]
    fn a_failed_probe_shows_the_reason_and_later_failures_keep_the_data(
        cx: &mut gpui::TestAppContext,
    ) {
        let dir = tempfile::tempdir().unwrap();
        let (shell, cx) = test_shell(cx, dir.path());
        let fail = Arc::new(Mutex::new(true));
        let calls = script(&shell, cx, fail.clone());
        shell.update(cx, |shell, cx| shell.sync_menu_bar(true, cx));
        cx.run_until_parked();
        assert!(
            lines(&shell, cx).contains(&"usage unavailable \u{2014} refresh failed".to_string()),
            "{:?}",
            lines(&shell, cx)
        );

        // A failed probe is retried after a minute, not left for five.
        *fail.lock().unwrap() = false;
        shell.update(cx, |shell, _| {
            shell.menu_bar.schedule.begin();
            shell.menu_bar.schedule.finish(
                Instant::now() - Duration::from_secs(menu_bar::USAGE_STALE_SECS + 1),
                false,
            );
        });
        shell.update(cx, |shell, cx| shell.sync_menu_bar(true, cx));
        cx.run_until_parked();
        assert!(lines(&shell, cx).contains(&"Default \u{b7} Claude Code".to_string()));
        let before = calls.lock().unwrap().len();

        // A later outright failure keeps the numbers on screen.
        *fail.lock().unwrap() = true;
        age_last_probe(&shell, cx, menu_bar::USAGE_PERIODIC_SECS + 1);
        shell.update(cx, |shell, cx| shell.sync_menu_bar(true, cx));
        cx.run_until_parked();
        assert!(calls.lock().unwrap().len() > before);
        assert!(lines(&shell, cx).contains(&"Default \u{b7} Claude Code".to_string()));
    }

    #[gpui::test]
    fn menu_usage_keeps_last_good_only_for_the_same_signed_in_account(
        cx: &mut gpui::TestAppContext,
    ) {
        let dir = tempfile::tempdir().unwrap();
        let (shell, cx) = test_shell(cx, dir.path());
        let response = Arc::new(Mutex::new(Ok(global())));
        let scripted = response.clone();
        shell.update(cx, |shell, cx| {
            shell.state.update(cx, |state, _| {
                state.accounts_rpc_override = Some(Arc::new(move |method, params| match method {
                    methods::LIST_AGENT_ACCOUNTS => {
                        assert_eq!(params["forceUsage"], true);
                        scripted.lock().unwrap().clone()
                    }
                    methods::LIST_MANAGED_ACCOUNTS => Ok(managed()),
                    methods::GET_QUOTA_SETTINGS => Ok(quota_settings()),
                    other => Err(format!("unexpected {other}")),
                }));
            });
        });
        let refresh = |cx: &mut gpui::VisualTestContext| {
            age_last_probe(&shell, cx, menu_bar::USAGE_STALE_SECS + 1);
            shell.update(cx, |shell, cx| {
                shell.handle_menu_bar_event(MenuEvent::WillOpen, cx)
            });
            cx.run_until_parked();
            lines(&shell, cx).join("\n").to_lowercase()
        };
        assert!(refresh(cx).contains("28%"));

        let mut snapshot: AgentAccountsSnapshot = serde_json::from_value(global()).unwrap();
        let good = snapshot.accounts[0].usage_windows.clone();
        snapshot.accounts[0].usage_windows.clear();
        let unavailable = serde_json::to_value(&snapshot).unwrap();
        for update in [Err("429".into()), Ok(unavailable.clone())] {
            *response.lock().unwrap() = update;
            let view = refresh(cx);
            assert!(view.contains("28%") && view.contains("stale"), "{view}");
        }

        snapshot.accounts[0].usage_windows = good;
        snapshot.accounts[0].usage_windows[0].used_fraction = 0.42;
        *response.lock().unwrap() = Ok(serde_json::to_value(&snapshot).unwrap());
        let recovered = refresh(cx);
        assert!(
            recovered.contains("42%") && !recovered.contains("28%"),
            "{recovered}"
        );

        snapshot.accounts[0].id = "different-account".into();
        snapshot.accounts[0].usage_windows.clear();
        *response.lock().unwrap() = Ok(serde_json::to_value(&snapshot).unwrap());
        assert!(
            !refresh(cx).contains("42%"),
            "old account's usage survived a switch"
        );

        *response.lock().unwrap() = Ok(global());
        assert!(refresh(cx).contains("28%"));
        snapshot.accounts.clear();
        *response.lock().unwrap() = Ok(serde_json::to_value(&snapshot).unwrap());
        assert!(!refresh(cx).contains("28%"), "usage survived sign-out");
        *response.lock().unwrap() = Ok(unavailable);
        assert!(
            !refresh(cx).contains("28%"),
            "sign-in recovered a cleared value"
        );
    }
}
