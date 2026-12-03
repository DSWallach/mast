//! Full Work Item Details (`WorkItemDetails`) hosted as a right-pane tab,
//! opened from the `+` menu (or the empty surface picker) for the active
//! chat's assigned work item.
use std::sync::Arc;

use super::*;
use crate::work_outline::details_panel::{DetailsEvent, SPACE_ROOT_ITEM_ID, WorkItemDetails};
use crate::work_outline::model::OutlineChat;

/// State backing one [`RightSurface::WorkItem`] tab.
pub(super) struct WorkItemTab {
    pub(super) panel_key: String,
    pub(super) space_id: String,
    pub(super) item_id: String,
    pub(super) details: Entity<WorkItemDetails>,
    pub(super) _events: Subscription,
}

impl Shell {
    /// The active chat's assigned `(space_id, work_item_id)`, if any.
    pub(super) fn active_chat_work_item(&self, cx: &App) -> Option<(String, String)> {
        if self.active_chat.is_empty() {
            return None;
        }
        let state = self.state.read(cx);
        let chat = state.chats.iter().find(|chat| chat.id == self.active_chat)?;
        let space_id = chat.space_id.as_deref()?;
        let outline = state.work_outline(space_id);
        let snapshot = outline.snapshot()?;
        let item_id = crate::chat_work_context::assigned_item(snapshot, &chat.id)?;
        Some((space_id.to_owned(), item_id.to_owned()))
    }

    /// Title and tooltip detail for one open Work Item right-pane tab.
    pub(super) fn work_item_tab_title(
        &self,
        id: u64,
        cx: &App,
    ) -> Option<(SharedString, Option<SharedString>)> {
        let tab = self.work_item_tabs.get(&id)?;
        let title = if tab.item_id == SPACE_ROOT_ITEM_ID {
            "Space root".to_owned()
        } else {
            self.state
                .read(cx)
                .work_outline(&tab.space_id)
                .snapshot()
                .and_then(|snapshot| snapshot.item(&tab.item_id))
                .map(|item| item.title.trim())
                .filter(|title| !title.is_empty())
                .unwrap_or("Work item")
                .to_owned()
        };
        let shared: SharedString = title.into();
        Some((shared.clone(), Some(shared)))
    }

    fn build_work_item_outline_chats(&self, cx: &App) -> Arc<Vec<OutlineChat>> {
        let state = self.state.read(cx);
        let now = chrono::Utc::now();
        let chats = state
            .chats
            .iter()
            .map(|chat| {
                let pr_number = self
                    .chat_header_links
                    .get(&chat.id)
                    .and_then(|entry| entry.status.as_ref())
                    .and_then(|status| {
                        crate::chat_metadata::HeaderLinks::from_status(status)
                            .prs
                            .first()
                            .map(|pr| pr.number)
                    });
                OutlineChat {
                    id: chat.id.clone(),
                    space_id: chat.space_id.clone(),
                    parent_chat_id: chat.parent_chat_id.clone(),
                    title: chat
                        .title
                        .clone()
                        .unwrap_or_else(|| "New session".to_owned()),
                    status: state.display_status_for(chat, now),
                    archived: chat.archived,
                    stale: false,
                    branch: chat.branch.clone(),
                    harness: Some(
                        crate::chat_metadata::chat_model_summary(chat)
                            .0
                            .unwrap_or_else(|| "default model".to_owned()),
                    ),
                    pr_number,
                    visible: !crate::state::chat_hidden_by_standing_role(chat),
                    activity: chat
                        .last_message_at
                        .unwrap_or(chat.created_at)
                        .timestamp_millis(),
                    launch_role: chat.launch_role,
                    tool_failures: state
                        .session_for(&chat.id)
                        .and_then(|s| s.last_turn_tool_failures.clone()),
                }
            })
            .collect();
        Arc::new(chats)
    }

    fn sync_work_item_details(&self, details: &Entity<WorkItemDetails>, cx: &mut Context<Self>) {
        let space_id = details.read(cx).space_id.clone();
        let snapshot = self
            .state
            .read(cx)
            .work_outline(&space_id)
            .snapshot()
            .cloned();
        let chats = self.build_work_item_outline_chats(cx);
        details.update(cx, |details, _| details.set_data(snapshot, chats));
    }

    fn create_work_item_details(
        &mut self,
        tab_id: u64,
        space_id: String,
        item_id: String,
        cx: &mut Context<Self>,
    ) -> (Entity<WorkItemDetails>, Subscription) {
        let chat_ids = self
            .state
            .read(cx)
            .work_outline(&space_id)
            .snapshot()
            .and_then(|snapshot| snapshot.items.iter().find(|item| item.id == item_id))
            .map(|item| item.chat_ids.clone())
            .unwrap_or_default();
        for chat_id in chat_ids {
            self.load_branch_review_target(chat_id, cx);
        }
        let state = self.state.clone();
        let shell = cx.weak_entity();
        let details = cx.new(|cx| {
            let mut details = WorkItemDetails::new(state, shell, space_id, item_id, cx);
            details.panel_surface = true;
            details
        });
        self.sync_work_item_details(&details, cx);
        let events = cx.subscribe(&details, move |this: &mut Self, _, event, cx| match event {
            // `request_close` already confirmed any discard.
            DetailsEvent::Close => this.complete_work_item_close(tab_id, cx),
            DetailsEvent::OpenChat(chat_id) => this.open_chat(chat_id.clone(), cx),
            DetailsEvent::OpenItem { space_id, item_id } => {
                this.navigate_work_item_tab(tab_id, space_id.clone(), item_id.clone(), false, cx);
            }
            DetailsEvent::OpenProposals { space_id, item_id } => {
                this.navigate_work_item_tab(tab_id, space_id.clone(), item_id.clone(), true, cx);
            }
            DetailsEvent::ReassociateChat {
                space_id,
                chat_id,
                work_item_id,
            } => {
                let outline = this.ensure_overview_page(cx).read(cx).outline_entity();
                outline.update(cx, |outline, cx| {
                    outline.reassociate_chat(space_id, chat_id, work_item_id.clone(), cx)
                });
            }
            DetailsEvent::SetRole { space_id, item_id, choice } => {
                let (space_id, item_id, choice) = (space_id.clone(), item_id.clone(), *choice);
                this.open_set_role(&space_id, &item_id, choice, cx);
            }
            DetailsEvent::StartChat { space_id, item_id } => {
                let page = this.ensure_overview_page(cx);
                if let Err(notice) = page.update(cx, |overview, cx| {
                    overview.start_chat_for_item(space_id.clone(), item_id.clone(), cx)
                }) {
                    this.show_notice(notice, None, cx);
                }
            }
            DetailsEvent::StartPrReview {
                space_id,
                item_id,
                action,
            } => {
                let page = this.ensure_overview_page(cx);
                if let Err(notice) = page.update(cx, |overview, cx| {
                    overview.start_pr_review_for_item(
                        space_id.clone(),
                        item_id.clone(),
                        *action,
                        cx,
                    )
                }) {
                    this.show_notice(notice, None, cx);
                }
            }
            DetailsEvent::NewFromTemplate {
                space_id,
                template_id,
            } => {
                let mut flow = crate::work_outline::outline_view::templates::TemplateFlow::new(
                    space_id.clone(),
                    None,
                );
                flow.template_id = template_id.clone();
                this.open_overview(cx);
                let outline = this.ensure_overview_page(cx).read(cx).outline_entity();
                outline.update(cx, |outline, cx| {
                    outline.request_new_from_template(flow, cx)
                });
            }
            DetailsEvent::Notice { text, .. } => {
                this.show_notice(text.clone(), None, cx);
            }
            DetailsEvent::OpenDirectiveDiff { space_id, item_id } => {
                this.open_directive_diff(space_id.clone(), item_id.clone(), cx);
            }
            DetailsEvent::AddLinearIssues { space_id, item_id } => {
                this.open_overview(cx);
                let page = this.ensure_overview_page(cx);
                if let Err(notice) = page.update(cx, |overview, cx| {
                    overview.open_project_issue_picker(space_id.clone(), item_id.clone(), cx)
                }) {
                    this.show_notice(notice, None, cx);
                }
            }
        });
        (details, events)
    }

    /// Open (or focus, if already open) a right-pane tab rendering the full
    /// [`WorkItemDetails`] view for the active chat's work item.
    pub(super) fn add_work_item_surface(&mut self, cx: &mut Context<Self>) {
        let Some((space_id, item_id)) = self.active_chat_work_item(cx) else {
            return;
        };
        let key = self.panel_key(cx);
        if let Some(existing_id) = self.right_tabs.get(&key).and_then(|tabs| {
            tabs.iter().find_map(|surface| match surface {
                RightSurface::WorkItem(id) => self
                    .work_item_tabs
                    .get(id)
                    .filter(|tab| tab.space_id == space_id && tab.item_id == item_id)
                    .map(|_| *id),
                _ => None,
            })
        }) {
            self.set_surfaces_open(true, cx);
            self.set_right_active(RightSurface::WorkItem(existing_id), cx);
            return;
        }
        self.work_item_tab_seq += 1;
        let id = self.work_item_tab_seq;
        let (details, events) =
            self.create_work_item_details(id, space_id.clone(), item_id.clone(), cx);
        self.work_item_tabs.insert(
            id,
            WorkItemTab {
                panel_key: key.clone(),
                space_id,
                item_id,
                details,
                _events: events,
            },
        );
        self.right_tabs
            .entry(key)
            .or_default()
            .push(RightSurface::WorkItem(id));
        self.set_surfaces_open(true, cx);
        self.set_right_active(RightSurface::WorkItem(id), cx);
    }

    fn replace_work_item_tab(
        &mut self,
        tab_id: u64,
        space_id: String,
        item_id: String,
        open_proposals: bool,
        cx: &mut Context<Self>,
    ) {
        let Some(panel_key) = self
            .work_item_tabs
            .get(&tab_id)
            .map(|tab| tab.panel_key.clone())
        else {
            return;
        };
        let (details, events) =
            self.create_work_item_details(tab_id, space_id.clone(), item_id.clone(), cx);
        if open_proposals {
            details.update(cx, |details, cx| details.open_proposals(cx));
        }
        self.work_item_tabs.insert(
            tab_id,
            WorkItemTab {
                panel_key,
                space_id,
                item_id,
                details,
                _events: events,
            },
        );
        cx.notify();
    }

    fn navigate_work_item_tab(
        &mut self,
        tab_id: u64,
        space_id: String,
        item_id: String,
        open_proposals: bool,
        cx: &mut Context<Self>,
    ) {
        let Some(tab) = self.work_item_tabs.get(&tab_id) else {
            return;
        };
        if tab.space_id == space_id && tab.item_id == item_id {
            if open_proposals {
                tab.details
                    .clone()
                    .update(cx, |details, cx| details.open_proposals(cx));
            }
            return;
        }
        let current = tab.details.clone();
        if !current.read(cx).has_unsaved_draft(cx) {
            self.replace_work_item_tab(tab_id, space_id, item_id, open_proposals, cx);
            return;
        }
        let shell = cx.weak_entity();
        // The details panel opens the confirmation through the shell.
        cx.defer(move |cx| {
            current.update(cx, |details, cx| {
                details.confirm_discard(cx, move |cx| {
                    let _ = shell.update(cx, |this, cx| {
                        this.replace_work_item_tab(tab_id, space_id, item_id, open_proposals, cx);
                    });
                });
            });
        });
    }

    /// Close a [`RightSurface::WorkItem`] tab, guarding unsaved drafts.
    pub(super) fn close_work_item_surface(&mut self, id: u64, cx: &mut Context<Self>) {
        if let Some(details) = self.work_item_tabs.get(&id).map(|tab| tab.details.clone())
            && details.read(cx).has_unsaved_draft(cx)
        {
            self.set_right_active(RightSurface::WorkItem(id), cx);
            let shell = cx.weak_entity();
            cx.defer(move |cx| {
                details.update(cx, |details, cx| {
                    details.confirm_discard(cx, move |cx| {
                        let _ = shell.update(cx, |this, cx| this.complete_work_item_close(id, cx));
                    });
                });
            });
            return;
        }
        self.complete_work_item_close(id, cx);
    }

    pub(super) fn complete_work_item_close(&mut self, id: u64, cx: &mut Context<Self>) {
        let surface = RightSurface::WorkItem(id);
        let panel_key = self
            .work_item_tabs
            .remove(&id)
            .map(|tab| tab.panel_key)
            .unwrap_or_else(|| self.panel_key(cx));
        if let Some(tabs) = self.right_tabs.get_mut(&panel_key) {
            tabs.retain(|candidate| *candidate != surface);
        }
        self.panels.update(&panel_key, |panel| {
            if panel.right_active == surface {
                panel.right_active = RightSurface::Picker;
            }
        });
        self.collapse_surfaces_if_empty(&panel_key, cx);
        cx.notify();
    }

    pub(super) fn render_work_item_tab(&mut self, id: u64, cx: &mut Context<Self>) -> AnyElement {
        let Some(details) = self.work_item_tabs.get(&id).map(|tab| tab.details.clone()) else {
            return self.render_surface_picker(cx);
        };
        self.sync_work_item_details(&details, cx);
        div()
            .flex_1()
            .min_h_0()
            .w_full()
            .h_full()
            .child(details)
            .into_any_element()
    }
}

#[cfg(test)]
mod tests {
    use chrono::TimeZone;
    use gpui::{AppContext, TestAppContext, VisualTestContext};

    use super::*;
    use crate::work_outline::store::{fixture_ids::*, fixture_snapshot};

    struct WorkItemTabHost {
        shell: Entity<Shell>,
        _data_dir: tempfile::TempDir,
    }

    impl Render for WorkItemTabHost {
        fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
            let (tabs, body) = self.shell.update(cx, |shell, cx| {
                let tabs = shell.render_right_tab_strip(cx);
                let body = match shell.resolved_right_active(cx) {
                    RightSurface::WorkItem(id) => shell.render_work_item_tab(id, cx),
                    RightSurface::Settings => shell.render_settings_tab(cx),
                    RightSurface::Picker => shell.render_surface_picker(cx),
                    _ => div().into_any_element(),
                };
                (tabs, body)
            });
            div()
                .w(px(520.0))
                .h(px(800.0))
                .flex()
                .flex_col()
                .child(div().w_full().h(px(40.0)).flex_none().child(tabs))
                .child(div().flex_1().min_h_0().w_full().child(body))
        }
    }

    fn fixture_chat(id: &str) -> mast_proto::Chat {
        let mut chat: mast_proto::Chat = serde_json::from_value(serde_json::json!({
            "id": id,
            "deviceId": "device",
            "title": format!("Title of {id}"),
            "archived": false,
            "cwd": format!("/work/{id}"),
            "branch": "feature/sidebar-item",
            "checkoutId": null,
            "config": null,
            "lastMessagePreview": null,
            "lastMessageAt": null,
            "createdAt": chrono::Utc.timestamp_opt(5, 0).unwrap(),
            "spaceId": "s1",
        }))
        .unwrap();
        chat.space_id = Some("s1".into());
        chat
    }

    fn setup<'a>(
        cx: &'a mut TestAppContext,
        chat_id: &'static str,
    ) -> (Entity<Shell>, &'a mut VisualTestContext) {
        let dir = tempfile::tempdir().unwrap();
        cx.update(|cx| {
            gpui_base::init(cx);
            cx.set_global(Theme::default());
            crate::app_menus::init(cx);
            crate::settings::init(crate::settings::UiSettings::default(), dir.path(), cx);
        });
        let (host, vcx) = cx.add_window_view(move |_, cx| {
            let shell = cx.new(|cx| {
                let state = cx.new(|_| AppState::new());
                state.update(cx, |state, _| {
                    state.set_work_outline_for_test(fixture_snapshot("s1"));
                    state.chats = [CHAT_API, CHAT_LOOSE_A, CHAT_UI]
                        .iter()
                        .map(|id| fixture_chat(id))
                        .collect();
                    state.selected_chat = Some(chat_id.into());
                });
                let mut shell = Shell::new(
                    state,
                    EngineBootConfig {
                        data_dir: dir.path().into(),
                        ipc_port: 0,
                        edge_url: "http://127.0.0.1:1".into(),
                        edge_token: None,
                        org_id: None,
                        workos_client_id: None,
                        default_harness: mast_proto::HarnessId::Mock,
                    },
                    cx,
                );
                shell.active_chat = chat_id.into();
                shell.set_surfaces_open(true, cx);
                shell.set_right_active(RightSurface::Item, cx);
                shell
            });
            WorkItemTabHost {
                shell,
                _data_dir: dir,
            }
        });
        let shell = host.read_with(vcx, |host, _| host.shell.clone());
        vcx.update(|window, cx| window.draw(cx).clear());
        (shell, vcx)
    }

    #[gpui::test]
    fn plus_menu_hides_work_item_when_chat_has_no_work_item(cx: &mut TestAppContext) {
        let (shell, vcx) = setup(cx, CHAT_LOOSE_A);
        shell.update(vcx, |shell, cx| {
            shell.right_plus.open(());
            cx.notify();
        });
        vcx.update(|window, cx| window.draw(cx).clear());
        assert!(
            vcx.debug_bounds("right-plus-settings-row").is_some(),
            "+ menu should still render its other entries"
        );
        assert!(
            vcx.debug_bounds("right-plus-work-item-row").is_none(),
            "+ menu must hide Work item when the chat has no work item"
        );

        // The surface picker mirrors the + menu.
        shell.update(vcx, |shell, cx| {
            shell.close_right_plus(cx);
            shell.set_right_active(RightSurface::Picker, cx);
        });
        vcx.update(|window, cx| window.draw(cx).clear());
        assert!(
            vcx.debug_bounds("surface-card-work-item").is_none(),
            "picker must hide Work item when the chat has no work item"
        );

        // Direct call is also a no-op.
        shell.update(vcx, |shell, cx| shell.add_work_item_surface(cx));
        shell.read_with(vcx, |shell, cx| {
            assert!(shell.work_item_tabs.is_empty());
            assert!(shell.right_tabs.get(&shell.panel_key(cx)).is_none_or(Vec::is_empty));
        });
    }

    #[gpui::test]
    fn plus_menu_opens_full_work_item_details_tab_and_focuses_without_duplicating(
        cx: &mut TestAppContext,
    ) {
        let (shell, vcx) = setup(cx, CHAT_API);
        shell.update(vcx, |shell, cx| {
            shell.right_plus.open(());
            cx.notify();
        });
        vcx.update(|window, cx| window.draw(cx).clear());
        let row = vcx
            .debug_bounds("right-plus-work-item-row")
            .expect("+ menu must offer Work item for a chat with a work item")
            .center();
        vcx.simulate_click(row, gpui::Modifiers::default());
        vcx.update(|window, cx| window.draw(cx).clear());

        let tab_id = shell.read_with(vcx, |shell, cx| {
            let RightSurface::WorkItem(id) = shell.resolved_right_active(cx) else {
                panic!("expected WorkItem surface to be active");
            };
            let rows = shell.right_surface_rows(cx);
            assert_eq!(rows.len(), 1);
            assert_eq!(rows[0].0, RightSurface::WorkItem(id));
            assert_eq!(rows[0].1.as_ref(), "API");
            id
        });
        // Full WorkItemDetails page is rendered (not a reduced summary).
        assert!(vcx.debug_bounds("work-item-details").is_some());
        assert!(vcx.debug_bounds("work-item-title").is_some());
        assert!(vcx.debug_bounds("work-item-start-chat").is_some());
        assert!(vcx.debug_bounds("details-expand-all").is_some());
        assert!(vcx.debug_bounds("work-item-crumb-space-root").is_some());

        // Switching to another tab and clicking Work item in '+' again focuses
        // the existing tab instead of opening a duplicate.
        shell.update(vcx, |shell, cx| {
            shell.add_settings_surface(cx);
            shell.right_plus.open(());
            cx.notify();
        });
        vcx.update(|window, cx| window.draw(cx).clear());
        assert_eq!(
            shell.read_with(vcx, |s, cx| s.resolved_right_active(cx)),
            RightSurface::Settings
        );
        let row = vcx
            .debug_bounds("right-plus-work-item-row")
            .expect("Work item row visible")
            .center();
        vcx.simulate_click(row, gpui::Modifiers::default());
        vcx.update(|window, cx| window.draw(cx).clear());
        shell.read_with(vcx, |shell, cx| {
            assert_eq!(
                shell.resolved_right_active(cx),
                RightSurface::WorkItem(tab_id)
            );
            let work_item_count = shell.right_tabs[&shell.panel_key(cx)]
                .iter()
                .filter(|surface| matches!(surface, RightSurface::WorkItem(_)))
                .count();
            assert_eq!(work_item_count, 1, "must not open a duplicate work item tab");
        });
    }

    #[gpui::test]
    fn work_item_tab_persists_per_chat_and_closes_cleanly(cx: &mut TestAppContext) {
        let (shell, vcx) = setup(cx, CHAT_API);
        shell.update(vcx, |shell, cx| shell.add_work_item_surface(cx));
        let tab_id = shell.read_with(vcx, |shell, cx| {
            let RightSurface::WorkItem(id) = shell.resolved_right_active(cx) else {
                panic!("expected WorkItem surface");
            };
            id
        });

        // Switch to another chat: the tab belongs only to CHAT_API.
        shell.update(vcx, |shell, cx| {
            shell.active_chat = CHAT_UI.into();
            cx.notify();
        });
        shell.read_with(vcx, |shell, cx| {
            assert_ne!(
                shell.resolved_right_active(cx),
                RightSurface::WorkItem(tab_id)
            );
            assert!(shell.right_tabs.get(CHAT_UI).is_none_or(Vec::is_empty));
        });

        // Switch back: the WorkItem tab is still present and active.
        shell.update(vcx, |shell, cx| {
            shell.active_chat = CHAT_API.into();
            cx.notify();
        });
        shell.read_with(vcx, |shell, cx| {
            assert_eq!(
                shell.resolved_right_active(cx),
                RightSurface::WorkItem(tab_id)
            );
            assert_eq!(
                shell.right_tabs.get(CHAT_API).map(Vec::as_slice),
                Some(&[RightSurface::WorkItem(tab_id)][..])
            );
        });

        // Close cleans up entity and tab list.
        shell.update_in(vcx, |shell, window, cx| {
            shell.close_right_surface(RightSurface::WorkItem(tab_id), window, cx);
        });
        shell.read_with(vcx, |shell, cx| {
            assert!(shell.work_item_tabs.is_empty());
            assert!(shell.right_tabs.get(CHAT_API).is_none_or(Vec::is_empty));
            assert_eq!(shell.resolved_right_active(cx), RightSurface::Picker);
        });
    }

    #[gpui::test]
    fn work_item_tab_navigates_on_breadcrumb_and_guards_unsaved_draft(cx: &mut TestAppContext) {
        let (shell, vcx) = setup(cx, CHAT_API);
        shell.update(vcx, |shell, cx| shell.add_work_item_surface(cx));
        vcx.update(|window, cx| window.draw(cx).clear());
        let tab_id = shell.read_with(vcx, |shell, cx| {
            let RightSurface::WorkItem(id) = shell.resolved_right_active(cx) else {
                panic!("expected WorkItem surface");
            };
            id
        });

        // Unsaved title edit blocks immediate close and opens discard confirmation.
        let details = shell.read_with(vcx, |shell, _| shell.work_item_tabs[&tab_id].details.clone());
        details.update_in(vcx, |details, window, cx| {
            details.begin_title_draft("Unsaved API title", window, cx);
        });
        shell.update_in(vcx, |shell, window, cx| {
            shell.close_right_surface(RightSurface::WorkItem(tab_id), window, cx);
        });
        shell.read_with(vcx, |shell, _| {
            assert!(
                shell.work_item_tabs.contains_key(&tab_id),
                "dirty tab must wait for discard confirmation"
            );
            assert!(
                matches!(
                    shell.work_outline_modal,
                    Some(super::work_outline_ui::WorkOutlineModal::Confirm(_))
                ),
                "discard confirmation modal must open"
            );
        });

        // Confirming discard completes the close.
        shell.update_in(vcx, |shell, window, cx| {
            shell.resolve_work_outline_modal(true, window, cx);
        });
        vcx.run_until_parked();
        shell.read_with(vcx, |shell, _| {
            assert!(shell.work_item_tabs.is_empty());
        });

        // Reopen and click the Space root breadcrumb: navigates in place.
        shell.update(vcx, |shell, cx| shell.add_work_item_surface(cx));
        vcx.update(|window, cx| window.draw(cx).clear());
        let tab_id = shell.read_with(vcx, |shell, cx| {
            let RightSurface::WorkItem(id) = shell.resolved_right_active(cx) else {
                panic!("expected WorkItem surface");
            };
            id
        });
        let crumb = vcx
            .debug_bounds("work-item-crumb-space-root")
            .expect("Space root breadcrumb must render")
            .center();
        vcx.simulate_click(crumb, gpui::Modifiers::default());
        vcx.run_until_parked();
        vcx.update(|window, cx| window.draw(cx).clear());
        shell.read_with(vcx, |shell, cx| {
            assert_eq!(shell.work_item_tabs[&tab_id].item_id, SPACE_ROOT_ITEM_ID);
            let rows = shell.right_surface_rows(cx);
            assert_eq!(rows[0].1.as_ref(), "Space root");
        });
    }
}
