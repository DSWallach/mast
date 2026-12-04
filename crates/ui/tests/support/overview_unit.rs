    use super::*;
    use crate::ui_style::UiLayout::Compact;
    use gpui::{TestAppContext, VisualTestContext};

    struct Host {
        shell: Entity<Shell>,
        _observation: Subscription,
    }

    impl Render for Host {
        fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
            self.shell.update(cx, |shell, cx| {
                shell.viewport_width = f32::from(window.viewport_size().width);
                let theme = Theme::of(cx).clone();
                let sidebar = shell.render_chat_sidebar(&theme, cx);
                let (sidebar, floating) = shell.place_overview_sidebar(sidebar, cx);
                let main = shell.render_main(window, 800.0, 800.0, cx);
                div()
                    .size_full()
                    .relative()
                    .capture_key_down(cx.listener(Shell::on_key_down_capture))
                    .child(div().size_full().flex().child(sidebar).child(main))
                    .children(floating)
                    .children(shell.render_work_outline_modal(window.viewport_size(), window, cx))
            })
        }
    }

    pub(in crate::shell) fn setup(
        cx: &mut TestAppContext,
    ) -> (tempfile::TempDir, Entity<Shell>, &mut VisualTestContext) {
        setup_with_saved_settings(cx, None)
    }

    fn setup_with_saved_settings(
        cx: &mut TestAppContext,
        saved: Option<serde_json::Value>,
    ) -> (tempfile::TempDir, Entity<Shell>, &mut VisualTestContext) {
        let dir = tempfile::tempdir().unwrap();
        let ui_settings = if let Some(saved) = saved {
            std::fs::write(settings::UiSettings::path(dir.path()), saved.to_string()).unwrap();
            settings::UiSettings::load_for_startup(dir.path())
        } else {
            settings::UiSettings::default()
        };
        cx.update(|cx| {
            gpui_base::init(cx);
            settings::init(ui_settings, dir.path(), cx);
            cx.set_global(Theme::default());
            crate::history::init(
                Default::default(),
                Default::default(),
                Default::default(),
                Default::default(),
                cx,
            );
            crate::app_menus::init(cx);
        });
        let shell = cx.new(|cx| {
            let state = cx.new(|_| {
                let mut state = AppState::new();
                state.data_dir = Some(dir.path().into());
                state.auto_selected = true;
                state.no_project = true;
                state.chats_synced = true;
                state.selected_chat = Some("chat".into());
                state.workspace_scope = Some(mast_proto::WorkspaceScope::Local);
                state.local_device_id = Some("local".into());
                state.chats = vec![
                    serde_json::from_value(serde_json::json!({
                        "id": "chat", "deviceId": "local", "title": "Existing chat",
                        "createdAt": "2026-11-01T00:00:00Z", "archived": false
                    }))
                    .unwrap(),
                ];
                state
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
            shell.splash = SplashPhase::Gone;
            shell.debug_gate = Some(GatePhase::Ready);
            shell
        });
        let view = shell.clone();
        let (_, vcx) = cx.add_window_view(move |_, cx| Host {
            _observation: cx.observe(&view, |_, _, cx| cx.notify()),
            shell: view,
        });
        vcx.run_until_parked();
        vcx.update(|window, cx| window.draw(cx).clear());
        (dir, shell, vcx)
    }

    #[gpui::test]
    fn overview_column_stays_beside_chat_and_workspace_destinations(cx: &mut TestAppContext) {
        let (_dir, shell, vcx) = setup(cx);
        let navigation = vcx
            .debug_bounds("overview-navigation")
            .expect("persistent navigation");
        assert!(f32::from(navigation.left()) < 360.0);
        assert!(
            vcx.debug_bounds("overview-chat-panel").is_none(),
            "Shell hosts the live chat"
        );
        let page = shell.read_with(vcx, |shell, _| shell.overview_page.clone().unwrap());
        page.update(vcx, |page, cx| page.open_required_actions(cx));
        vcx.run_until_parked();
        vcx.update(|window, cx| window.draw(cx).clear());
        shell.read_with(vcx, |shell, cx| {
            assert_eq!(shell.route, Route::Overview);
            assert_eq!(shell.state.read(cx).selected_chat.as_deref(), Some("chat"));
        });
        assert!(vcx.debug_bounds("overview-navigation").is_some());
        assert!(vcx.debug_bounds("overview-chat-panel").is_none());
        page.update(vcx, |page, cx| page.close_required_actions(cx));
        vcx.run_until_parked();
        shell.read_with(vcx, |shell, cx| {
            assert_eq!(shell.route, Route::Chat);
            assert_eq!(shell.state.read(cx).selected_chat.as_deref(), Some("chat"));
        });
    }

    #[gpui::test]
    fn required_action_opens_chat_in_another_space(cx: &mut TestAppContext) {
        use crate::work_outline::required_actions::fixture::request;
        use crate::work_outline::store::{WorkOutlineLoad, fixture_ids::UI, fixture_snapshot};

        let (_dir, shell, vcx) = setup(cx);
        let overview = shell.update(vcx, |shell, cx| {
            shell.settings.space_filter = Some("source".into());
            shell.state.update(cx, |state, cx| {
                state.spaces = ["source", "destination"]
                    .into_iter()
                    .map(|id| {
                        serde_json::from_value(serde_json::json!({
                            "id": id, "deviceId": "local", "path": format!("/work/{id}"),
                            "createdAt": "2026-11-01T00:00:00Z"
                        }))
                        .unwrap()
                    })
                    .collect();
                state.chats[0].space_id = Some("source".into());
                state.selected_space = Some("source".into());
                let mut origin = state.chats[0].clone();
                origin.id = "origin".into();
                origin.space_id = Some("destination".into());
                state.chats.push(origin);
                cx.notify();
            });
            shell.ensure_overview_page(cx)
        });
        overview.update(vcx, |overview, cx| {
            let mut snapshot = fixture_snapshot("destination");
            snapshot.user_action_requests.push(request(
                "decision", "destination", UI, "origin", "Answer the questions in chat",
            ));
            overview.set_outline_loads(
                [("destination".into(), WorkOutlineLoad::Ready(snapshot.into()))].into(),
                cx,
            );
            overview.open_required_action("decision".into(), cx);
        });
        redraw_assistant(vcx);
        let open = vcx
            .debug_bounds("required-actions-open-decision")
            .expect("the global Required Actions list includes the other Space")
            .center();
        vcx.simulate_click(open, gpui::Modifiers::default());
        redraw_assistant(vcx);
        shell.read_with(vcx, |shell, cx| {
            assert_eq!(shell.route, Route::Chat);
            let state = shell.state.read(cx);
            assert_eq!(state.selected_chat.as_deref(), Some("origin"));
            assert_eq!(state.selected_space.as_deref(), Some("destination"));
            assert_eq!(shell.settings.space_filter.as_deref(), Some("source"));
        });
        overview.read_with(vcx, |overview, _| {
            assert!(overview.required_actions_panel().is_none());
        });
    }

    #[gpui::test]
    fn shortcut_button_matches_other_outline_toolbar_controls(cx: &mut TestAppContext) {
        let (_dir, _shell, vcx) = setup(cx);
        let shortcut = vcx.debug_bounds("outline-shortcuts").unwrap();
        let new_item = vcx.debug_bounds("outline-new-item").unwrap();
        assert!((f32::from(shortcut.size.height) - f32::from(new_item.size.height)).abs() < 0.5);
    }

    /// Hidden session lists must not rebuild their rows or animation order
    /// when the persistent Overview navigation invalidates the sidebar.
    #[gpui::test]
    fn overview_repaints_leave_sessions_list_idle(cx: &mut TestAppContext) {
        let (_dir, shell, vcx) = setup(cx);
        let sentinel = vec![("previous-session-order".to_string(), 61.0)];
        shell.update(vcx, |shell, cx| {
            shell.sidebar_prev_order = sentinel.clone();
            shell.state.update(cx, |state, cx| {
                let mut archived = state.chats[0].clone();
                archived.id = "archived".into();
                archived.archived = true;
                state.chats.push(archived);
                cx.notify();
            });
            let key = shell.active_sidebar_pin_profile_key(cx).unwrap();
            *shell.settings.sidebar_pins_mut(key) = vec!["chat".into()];
            cx.notify();
        });
        for _ in 0..3 {
            redraw_assistant(vcx);
            shell.read_with(vcx, |shell, _| {
                assert_eq!(shell.sidebar_prev_order, sentinel);
                assert_eq!(shell.archived_section_builds, 0);
            });
        }
        assert!(vcx.debug_bounds("sidebar-sessions").is_none());
    }

    #[gpui::test]
    fn overview_highlights_pins_in_place(
        cx: &mut TestAppContext,
    ) {
        let (_dir, shell, vcx) = setup(cx);
        shell.update(vcx, |shell, cx| {
            let key = shell.active_sidebar_pin_profile_key(cx).unwrap();
            *shell.settings.sidebar_pins_mut(key) = vec!["chat".into()];
            shell.pinned_open = true;
            cx.notify();
        });
        vcx.run_until_parked();
        vcx.update(|window, cx| {
            window.refresh();
            window.draw(cx).clear();
        });
        assert!(vcx.debug_bounds("outline-pinned-chat-chat").is_some());
        assert!(vcx.debug_bounds("sidebar-pinned-section").is_none());
        assert!(vcx.debug_bounds("pinned-toggle").is_none());
        assert!(vcx.debug_bounds("sidebar-session-lists").is_none());
        assert!(vcx.debug_bounds("overview-navigation").is_some());
        let outline = shell.read_with(vcx, |shell, cx| {
            shell
                .overview_page
                .as_ref()
                .unwrap()
                .read(cx)
                .outline_entity()
        });
        let order = outline.read_with(vcx, |outline, _| {
            outline
                .model()
                .rows
                .iter()
                .map(|row| row.key.clone())
                .collect::<Vec<_>>()
        });
        shell.update(vcx, |shell, cx| {
            shell.set_chat_pinned("chat".into(), false, cx)
        });
        redraw_assistant(vcx);
        assert!(vcx.debug_bounds("outline-pinned-chat-chat").is_none());
        outline.read_with(vcx, |outline, _| {
            assert_eq!(
                outline
                    .model()
                    .rows
                    .iter()
                    .map(|row| row.key.clone())
                    .collect::<Vec<_>>(),
                order
            )
        });
    }

    #[gpui::test]
    fn changing_pins_reorders_overview_siblings(cx: &mut TestAppContext) {
        let (_dir, shell, vcx) = setup(cx);
        shell.update(vcx, |shell, cx| {
            shell.state.update(cx, |state, cx| {
                state.chats.push(
                    serde_json::from_value(serde_json::json!({
                        "id": "newer", "deviceId": "local", "title": "Newer chat",
                        "createdAt": "2026-11-02T00:00:00Z", "archived": false
                    }))
                    .unwrap(),
                );
                cx.notify();
            });
        });
        redraw_assistant(vcx);
        let outline = shell.read_with(vcx, |shell, cx| {
            shell
                .overview_page
                .as_ref()
                .unwrap()
                .read(cx)
                .outline_entity()
        });
        let positions = |vcx: &mut VisualTestContext| {
            outline.read_with(vcx, |outline, _| {
                (
                    outline
                        .model()
                        .position(&crate::work_outline::model::row_key::chat("chat"))
                        .unwrap(),
                    outline
                        .model()
                        .position(&crate::work_outline::model::row_key::chat("newer"))
                        .unwrap(),
                )
            })
        };
        let (older, newer) = positions(vcx);
        assert!(newer < older);
        shell.update(vcx, |shell, cx| {
            shell.set_chat_pinned("chat".into(), true, cx)
        });
        redraw_assistant(vcx);
        let (older, newer) = positions(vcx);
        assert!(older < newer);
        shell.update(vcx, |shell, cx| {
            shell.set_chat_pinned("chat".into(), false, cx)
        });
        redraw_assistant(vcx);
        let (older, newer) = positions(vcx);
        assert!(newer < older);
    }

    #[gpui::test]
    fn narrow_overview_overlays_then_restores_the_saved_wide_layout(cx: &mut TestAppContext) {
        let (_dir, shell, vcx) = setup(cx);
        let width = shell.read_with(vcx, |shell, _| shell.settings.sidebar_width);
        vcx.simulate_resize(gpui::size(px(600.0), px(900.0)));
        shell.update(vcx, |shell, cx| shell.open_overview(cx));
        vcx.run_until_parked();
        vcx.update(|window, cx| {
            window.refresh();
            window.draw(cx).clear();
        });
        assert!(vcx.debug_bounds("overview-sidebar-overlay").is_some());
        shell.read_with(vcx, |shell, _| assert_eq!(shell.sidebar_target(), 0.0));
        shell.update(vcx, |shell, cx| shell.open_chat("chat".into(), cx));
        vcx.run_until_parked();
        vcx.update(|window, cx| {
            window.refresh();
            window.draw(cx).clear();
        });
        assert!(vcx.debug_bounds("overview-sidebar-overlay").is_none());
        vcx.simulate_resize(gpui::size(px(1200.0), px(900.0)));
        vcx.run_until_parked();
        vcx.update(|window, cx| {
            window.refresh();
            window.draw(cx).clear();
        });
        assert!(vcx.debug_bounds("overview-navigation").is_some());
        shell.read_with(vcx, |shell, _| {
            assert_eq!(shell.settings.sidebar_width, width);
            assert!(!shell.settings.sidebar_collapsed);
        });
    }

    #[gpui::test]
    fn overview_search_leaves_sessions_pins_unchanged(cx: &mut TestAppContext) {
        let (_dir, shell, vcx) = setup(cx);
        let page = shell.read_with(vcx, |shell, _| shell.overview_page.clone().unwrap());
        shell.update(vcx, |shell, cx| {
            let key = shell.active_sidebar_pin_profile_key(cx).unwrap();
            *shell.settings.sidebar_pins_mut(key) = vec!["chat".into()];
        });
        page.update(vcx, |page, cx| {
            page.set_search_text_for_test("no matching chat", cx)
        });
        shell.update(vcx, |_, cx| cx.notify());
        vcx.run_until_parked();
        vcx.update(|window, cx| {
            window.refresh();
            window.draw(cx).clear();
        });
        assert!(vcx.debug_bounds("sidebar-session-lists").is_none());
        shell.read_with(vcx, |shell, cx| {
            assert_eq!(shell.state.read(cx).selected_chat.as_deref(), Some("chat"));
            assert_eq!(shell.active_sidebar_pins(cx), ["chat"]);
        });
    }

    #[gpui::test]
    fn filters_include_archived_and_historical_task_runs_and_can_be_cleared(
        cx: &mut TestAppContext,
    ) {
        let (_dir, shell, vcx) = setup(cx);
        let page = shell.read_with(vcx, |shell, _| shell.overview_page.clone().unwrap());
        shell.update(vcx, |shell, cx| {
            shell.state.update(cx, |state, cx| {
                let mut archived = state.chats[0].clone();
                archived.id = "archived".into();
                archived.title = Some("needle archived".into());
                archived.archived = true;
                let mut historical = state.chats[0].clone();
                historical.id = "historical".into();
                historical.title = Some("needle historical".into());
                historical.scheduled_task = Some("Task".into());
                historical.scheduled_task_info = Some(mast_proto::ScheduledChat {
                    task_id: "task".into(),
                    task_name: "Task".into(),
                    run_id: "old".into(),
                    session_created_at: Some(1),
                    ..Default::default()
                });
                let mut latest = historical.clone();
                latest.id = "latest".into();
                latest.title = Some("Latest run".into());
                latest
                    .scheduled_task_info
                    .as_mut()
                    .unwrap()
                    .session_created_at = Some(2);
                state.chats.extend([archived, historical, latest]);
                cx.notify();
            });
            cx.notify();
        });
        page.update(vcx, |page, cx| {
            page.set_search_text_for_test("needle", cx);
            let ids = page.sidebar_filter_ids(cx).unwrap();
            assert!(ids.contains("archived"));
            assert!(ids.contains("historical"));
            assert!(!ids.contains("latest"));
        });
        vcx.run_until_parked();
        vcx.update(|window, cx| {
            window.refresh();
            window.draw(cx).clear();
        });
        assert!(vcx.debug_bounds("sidebar-session-lists").is_none());
        let clear = vcx.debug_bounds("overview-clear-filters").unwrap().center();
        vcx.simulate_click(clear, gpui::Modifiers::default());
        vcx.run_until_parked();
        page.update(vcx, |page, cx| {
            assert!(page.sidebar_filter_ids(cx).is_none())
        });
    }

    #[gpui::test]
    fn narrow_overlay_starts_closed_and_escape_and_new_chat_dismiss_it(cx: &mut TestAppContext) {
        let (_dir, shell, vcx) = setup(cx);
        vcx.simulate_resize(gpui::size(px(600.0), px(900.0)));
        vcx.run_until_parked();
        shell.read_with(vcx, |shell, _| assert!(shell.overview_overlay_dismissed));
        shell.update(vcx, |shell, cx| shell.open_overview(cx));
        vcx.run_until_parked();
        let page = shell.read_with(vcx, |shell, _| shell.overview_page.clone().unwrap());
        page.update(vcx, |page, cx| page.set_search_text_for_test("needle", cx));
        vcx.update(|window, cx| {
            assert!(page.update(cx, |page, cx| page.focus_search(window, cx)));
        });
        vcx.simulate_keystrokes("escape");
        vcx.run_until_parked();
        page.update(vcx, |page, cx| {
            assert!(page.sidebar_filter_ids(cx).is_none())
        });
        shell.read_with(vcx, |shell, _| assert!(!shell.overview_overlay_dismissed));
        page.update(vcx, |page, cx| page.request_navigation_focus(cx));
        vcx.run_until_parked();
        vcx.simulate_keystrokes("escape");
        vcx.run_until_parked();
        shell.read_with(vcx, |shell, _| assert!(shell.overview_overlay_dismissed));
        shell.update(vcx, |shell, cx| {
            shell.open_overview(cx);
            shell.open_new_session(cx);
            assert!(shell.overview_overlay_dismissed);
        });
    }

    #[gpui::test]
    fn overview_hides_session_collections_and_preserves_custom_membership(cx: &mut TestAppContext) {
        let (_dir, shell, vcx) = setup(cx);
        shell.update(vcx, |shell, cx| {
            let key = shell.active_sidebar_pin_profile_key(cx).unwrap();
            shell.settings.sidebar_sections_by_profile.insert(key, vec![crate::settings::SidebarSection {
                id: "custom".into(), name: "Custom".into(), collapsed: false, session_ids: vec!["chat".into()],
            }]);
            let mut snapshot = mast_proto::WorkOutlineSnapshot::unavailable("space", true, 1);
            snapshot.available = true;
            snapshot.items = serde_json::from_value(serde_json::json!([
                {"id":"item","spaceId":"space","title":"Item","chatIds":["chat"]}
            ])).unwrap();
            shell.state.update(cx, |state, cx| {
                state.chats[0].space_id = Some("space".into());
                state.spaces = vec![serde_json::from_value(serde_json::json!({
                    "id":"space","deviceId":"local","path":"/workspace","createdAt":"2026-09-20T00:00:00Z"
                })).unwrap()];
                state.set_work_outline_for_test(snapshot);
                cx.notify();
            });
            shell.settings.sidebar_outline_groups = true;
        });
        redraw_assistant(vcx);
        shell.read_with(vcx, |shell, cx| {
            let key = shell.active_sidebar_pin_profile_key(cx).unwrap();
            let custom = shell.settings.sidebar_sections_by_profile.get(&key).unwrap();
            assert_eq!(custom.len(), 1);
            assert_eq!(custom[0].session_ids, vec!["chat"]);
        });
        assert!(vcx.debug_bounds("sidebar-session-lists").is_none());
    }

    #[gpui::test]
    fn compact_layout_shows_overview_and_survives_shell_saves(cx: &mut TestAppContext) {
        let (_dir, shell, vcx) = setup(cx);
        vcx.update(|window, cx| {
            crate::ui_style::init_with_layout(crate::ui_style::UiStyleId::Default, crate::ui_style::UiLayout::default(), cx);
            assert!(crate::ui_style::set_layout(Compact, window, cx));
        });
        shell.update(vcx, |shell, cx| {
            shell.schedule_save(cx);
            assert_eq!(shell.settings.ui_layout, Compact);
            assert!(shell.sidebar_shows_overview());
            assert_eq!(settings::current(cx).ui_layout, Compact);
        });
        vcx.update(|window, cx| {
            assert!(crate::ui_style::set_layout(crate::ui_style::UiLayout::default(), window, cx));
        });
        shell.update(vcx, |shell, cx| {
            shell.schedule_save(cx);
            assert!(shell.sidebar_shows_overview());
        });
    }

    #[gpui::test]
    fn legacy_sessions_settings_open_overview_and_keep_chat_navigation(cx: &mut TestAppContext) {
        let mut preferences = serde_json::to_value(settings::UiSettings::default()).unwrap();
        let legacy = serde_json::json!({
            "profileAtMigration": "existing",
            "futurePreference": {"keep": true},
            "sidebarOverview": false,
            "sidebarCollapsed": false,
            "sidebarWidth": 325.0,
            "sidebarPinnedSessionIdsByProfile": {"local": ["chat"]},
            "sidebarSectionsByProfile": {
                "local": [{"id":"old", "name":"Old section", "collapsed":true, "session_ids":["chat"]}]
            }
        });
        preferences.as_object_mut().unwrap().extend(legacy.as_object().unwrap().clone());
        let (dir, shell, vcx) = setup_with_saved_settings(cx, Some(preferences));
        let saved: serde_json::Value = serde_json::from_str(
            &std::fs::read_to_string(settings::UiSettings::path(dir.path())).unwrap(),
        ).unwrap();
        assert!(saved.get("sidebarOverview").is_none());
        assert!(saved.get("sidebarSectionsByProfile").is_none());
        assert_eq!(saved["futurePreference"], serde_json::json!({"keep": true}));
        assert_eq!(saved["sidebarPinnedSessionIdsByProfile"]["local"], serde_json::json!(["chat"]));
        assert!(vcx.debug_bounds("overview-navigation").is_some());
        assert!(vcx.debug_bounds("sidebar-sessions").is_none());
        assert!(vcx.debug_bounds("sidebar-overview").is_none());
        assert!(vcx.debug_bounds("sidebar-session-lists").is_none());
        assert!(vcx.debug_bounds("outline-pinned-chat-chat").is_some());
        shell.read_with(vcx, |shell, cx| {
            assert_eq!(shell.settings.sidebar_width, 325.0);
            assert_eq!(shell.state.read(cx).selected_chat.as_deref(), Some("chat"));
        });

        shell.update(vcx, |shell, cx| {
            shell.state.update(cx, |state, cx| {
                let mut other = state.chats[0].clone();
                other.id = "other".into();
                other.title = Some("Other chat".into());
                state.chats.push(other);
                cx.notify();
            });
        });
        redraw_assistant(vcx);
        let other = vcx.debug_bounds("outline-row-chat:other").unwrap().center();
        vcx.simulate_click(other, gpui::Modifiers::default());
        redraw_assistant(vcx);
        shell.update(vcx, |shell, cx| {
            assert_eq!(shell.state.read(cx).selected_chat.as_deref(), Some("other"));
            shell.jump_to_session(0, cx);
            assert_eq!(shell.state.read(cx).selected_chat.as_deref(), Some("chat"));
            shell.cycle_session(true, cx);
            assert_eq!(shell.state.read(cx).selected_chat.as_deref(), Some("other"));
            shell.set_chat_pinned("chat".into(), false, cx);
            shell.set_chat_pinned("chat".into(), true, cx);
        });
    }

    #[gpui::test]
    fn legacy_sessions_settings_keep_sidebar_collapsed_until_overview_is_revealed(
        cx: &mut TestAppContext,
    ) {
        let (_dir, shell, vcx) = setup_with_saved_settings(cx, Some(serde_json::json!({
            "sidebarOverview": false,
            "sidebarCollapsed": true
        })));
        shell.update(vcx, |shell, cx| {
            assert!(!shell.overview_navigation_visible());
            shell.open_overview(cx);
        });
        redraw_assistant(vcx);
        assert!(vcx.debug_bounds("overview-navigation").is_some());
        shell.read_with(vcx, |shell, cx| {
            assert!(shell.overview_navigation_visible());
            assert_eq!(shell.route, Route::Chat);
            assert_eq!(shell.state.read(cx).selected_chat.as_deref(), Some("chat"));
        });
    }

    fn seed_assistant(shell: &Entity<Shell>, vcx: &mut VisualTestContext) {
        shell.update(vcx, |shell, cx| shell.state.update(cx, |state, cx| {
            state.spaces = vec![serde_json::from_value(serde_json::json!({
                "id":"assistant-space", "deviceId":"local", "path":"/fixture/assistant", "createdAt":"2026-11-01T00:00:00Z"
            })).unwrap()];
            state.chats.push(serde_json::from_value(serde_json::json!({
                "id":"assistant", "deviceId":"local", "spaceId":"assistant-space", "title":"Daily assistant",
                "createdAt":"2026-11-01T00:00:00Z", "archived":false
            })).unwrap());
            state.personal_assistant.apply(mast_proto::PersonalAssistantReply {
                assistant: Some(mast_proto::PersonalAssistant::for_chat(state.chats.last().unwrap(), 0)),
                enabled: None,
            });
            cx.notify();
        }));
        redraw_assistant(vcx);
    }

    fn redraw_assistant(vcx: &mut VisualTestContext) {
        vcx.run_until_parked();
        vcx.update(|window, cx| {
            window.refresh();
            window.draw(cx).clear();
        });
    }

    #[gpui::test]
    fn needs_interaction_empty_hint_wraps_inside_narrow_overview(cx: &mut TestAppContext) {
        let (_dir, shell, vcx) = setup(cx);
        seed_assistant(&shell, vcx);
        shell.update(vcx, |shell, cx| {
            shell.state.update(cx, |state, cx| {
                state.apply_work_outline_frame(
                    "assistant-space",
                    mast_proto::WorkOutlineSnapshot {
                        space_id: "assistant-space".into(),
                        available: true,
                        synced: true,
                        ..Default::default()
                    },
                );
                cx.notify();
            })
        });
        redraw_assistant(vcx);
        let trigger = vcx.debug_bounds("overview-filter-menu").unwrap().center();
        vcx.simulate_click(trigger, gpui::Modifiers::default());
        redraw_assistant(vcx);
        let filter = vcx
            .debug_bounds("overview-filter-needs-interaction-menu")
            .unwrap()
            .center();
        vcx.simulate_click(filter, gpui::Modifiers::default());
        redraw_assistant(vcx);
        // Dismiss the filter menu so its floating layer cannot mask overflow.
        vcx.simulate_click(
            gpui::point(px(700.0), px(300.0)),
            gpui::Modifiers::default(),
        );
        for width in [240.0, 300.0, 360.0] {
            shell.update(vcx, |shell, cx| {
                shell.settings.sidebar_width = width;
                cx.notify();
            });
            redraw_assistant(vcx);
            let nav = vcx.debug_bounds("overview-navigation").unwrap();
            let copy = vcx
                .debug_bounds("outline-first-use-copy")
                .expect("first-use hint with no matching chats");
            assert!(
                copy.left() >= nav.left() && copy.right() <= nav.right(),
                "hint stays inside {width}px navigation: {copy:?} vs {nav:?}"
            );
            assert!(
                f32::from(copy.size.height) > 20.0,
                "long hint wraps: {copy:?}"
            );
        }
    }

    #[gpui::test]
    fn assistant_and_current_session_live_inside_overview_and_ignore_filters(
        cx: &mut TestAppContext,
    ) {
        let (_dir, shell, vcx) = setup_with_saved_settings(cx, Some(serde_json::json!({
            "sidebarOverview": false,
            "spaceFilter": "selected-space"
        })));
        seed_assistant(&shell, vcx);
        let page = shell.read_with(vcx, |shell, _| shell.overview_page.clone().unwrap());
        shell.update(vcx, |shell, cx| {
            shell.state.update(cx, |state, cx| {
                state.spaces.push(serde_json::from_value(serde_json::json!({
                    "id": "selected-space", "deviceId": "local",
                    "path": "/fixture/selected", "createdAt": "2026-11-01T00:00:00Z"
                })).unwrap());
                for chat in &state.chats {
                    assert_ne!(chat.space_id.as_deref(), Some("selected-space"));
                }
                cx.notify();
            });
        });
        page.update(vcx, |page, cx| {
            page.set_search_text_for_test("no matching chats", cx)
        });
        redraw_assistant(vcx);
        let nav = vcx.debug_bounds("overview-navigation").unwrap();
        for selector in ["overview-assistant", "overview-current-session"] {
            let card = vcx.debug_bounds(selector).unwrap();
            assert!(card.left() >= nav.left() && card.right() <= nav.right());
            assert!(card.top() >= nav.top() && card.bottom() <= nav.bottom());
        }
        assert!(vcx.debug_bounds("sidebar-personal-assistant").is_none());
        assert!(vcx.debug_bounds("sidebar-current-session").is_none());
        page.update(vcx, |page, cx| page.open_required_actions(cx));
        redraw_assistant(vcx);
        let current = vcx.debug_bounds("overview-current-session").unwrap().center();
        vcx.simulate_click(current, gpui::Modifiers::default());
        redraw_assistant(vcx);
        shell.read_with(vcx, |shell, cx| {
            assert_eq!(shell.route, Route::Chat);
            assert_eq!(shell.state.read(cx).selected_chat.as_deref(), Some("chat"));
        });
        page.update(vcx, |page, cx| page.open_required_actions(cx));
        redraw_assistant(vcx);
        let card = vcx.debug_bounds("overview-assistant").unwrap().center();
        vcx.simulate_click(card, gpui::Modifiers::default());
        redraw_assistant(vcx);
        shell.read_with(vcx, |shell, cx| {
            assert_eq!(shell.route, Route::Chat);
            assert_eq!(
                shell.state.read(cx).selected_chat.as_deref(),
                Some("assistant")
            );
        });
        assert!(
            vcx.debug_bounds("overview-current-session").is_none(),
            "same chat gets one card"
        );
        assert!(
            vcx.debug_bounds("overview-chat-panel").is_none(),
            "one live transcript host"
        );
        page.read_with(vcx, |page, _| {
            assert!(page.required_actions_panel().is_none())
        });
    }

    #[gpui::test]
    fn mast_manager_slot_shows_off_start_and_holder(cx: &mut TestAppContext) {
        let (_dir, shell, vcx) = setup(cx);
        let apply = |shell: &Entity<Shell>, vcx: &mut VisualTestContext, held: bool, enabled| {
            shell.update(vcx, |shell, cx| {
                shell.state.update(cx, |state, cx| {
                    let assistant = held.then(|| {
                        let chat = state.chats.iter().find(|c| c.id == "assistant").unwrap();
                        mast_proto::PersonalAssistant::for_chat(chat, 0)
                    });
                    state.personal_assistant.apply(mast_proto::PersonalAssistantReply {
                        assistant,
                        enabled,
                    });
                    cx.notify();
                })
            });
            redraw_assistant(vcx);
        };
        seed_assistant(&shell, vcx);
        assert!(vcx.debug_bounds("overview-assistant").is_some());
        assert!(vcx.debug_bounds("overview-mast-manager-off").is_none());

        apply(&shell, vcx, false, Some(false));
        assert!(vcx.debug_bounds("overview-assistant").is_none());
        assert!(vcx.debug_bounds("overview-mast-manager-off").is_some());
        assert!(vcx.debug_bounds("overview-mast-manager-settings").is_some());
        assert!(vcx.debug_bounds("overview-mast-manager-start").is_none());

        apply(&shell, vcx, false, Some(true));
        assert!(vcx.debug_bounds("overview-mast-manager-none").is_some());
        assert!(vcx.debug_bounds("overview-mast-manager-start").is_some());
        assert!(vcx.debug_bounds("overview-mast-manager-settings").is_none());

        apply(&shell, vcx, true, Some(true));
        assert!(vcx.debug_bounds("overview-assistant").is_some());
        assert!(vcx.debug_bounds("overview-mast-manager-none").is_none());
        assert!(vcx.debug_bounds("overview-mast-manager-digest").is_none());
        assert!(
            vcx.debug_bounds("overview-mast-manager-current").is_none(),
            "no Current badge while another chat is open"
        );
        let page = shell.read_with(vcx, |shell, _| shell.overview_page.clone().unwrap());
        page.update(vcx, |page, cx| page.pin_mast_manager_digest(true, cx));
        redraw_assistant(vcx);
        assert!(vcx.debug_bounds("overview-mast-manager-digest").is_some());
        let open = vcx
            .debug_bounds("overview-mast-manager-open-chat")
            .unwrap()
            .center();
        vcx.simulate_click(open, gpui::Modifiers::default());
        redraw_assistant(vcx);
        shell.read_with(vcx, |shell, cx| {
            assert_eq!(shell.state.read(cx).selected_chat.as_deref(), Some("assistant"));
        });
        assert!(
            vcx.debug_bounds("overview-mast-manager-current").is_some(),
            "the slot shows Mast Manager · Current once its chat is open"
        );
    }

    /// The digest card opens from the Mast Manager row's info icon only, and
    /// one click on the row opens its chat in the sidebar Overview and the
    /// full Overview, even straight after the card showed. (The card used to
    /// open on row hover in a menu layer whose outside-press guard swallowed
    /// that click.) A click on the icon never opens the chat.
    #[gpui::test]
    fn the_mast_manager_row_opens_on_one_click_and_its_info_icon_shows_the_card(cx: &mut TestAppContext) {
        for full in [false, true] {
            let saved = full.then(|| serde_json::json!({"sidebarOverview": false}));
            let (_dir, shell, vcx) = setup_with_saved_settings(cx, saved);
            seed_assistant(&shell, vcx);
            redraw_assistant(vcx);
            let row = vcx.debug_bounds("overview-assistant").unwrap();
            let info = vcx.debug_bounds("overview-mast-manager-info").unwrap();
            assert!(row.contains(&info.center()), "full={full}: the icon sits in the row");
            // The row's title, well clear of the icon.
            let title = gpui::point(row.left() + px(60.0), row.center().y);
            assert!(!info.contains(&title));

            vcx.simulate_mouse_move(title, None, gpui::Modifiers::default());
            redraw_assistant(vcx);
            assert!(
                vcx.debug_bounds("overview-mast-manager-digest").is_none(),
                "full={full}: hovering the row shows no card"
            );

            vcx.simulate_mouse_move(info.center(), None, gpui::Modifiers::default());
            redraw_assistant(vcx);
            assert!(
                vcx.debug_bounds("overview-mast-manager-digest").is_some(),
                "full={full}: hovering the icon shows the card"
            );
            vcx.simulate_click(info.center(), gpui::Modifiers::default());
            redraw_assistant(vcx);
            shell.read_with(vcx, |shell, cx| {
                assert_ne!(
                    shell.state.read(cx).selected_chat.as_deref(),
                    Some("assistant"),
                    "full={full}: a click on the icon does not open the chat"
                );
            });

            // Straight from the icon (the card may still be lingering) to one
            // click on the row.
            vcx.simulate_click(title, gpui::Modifiers::default());
            redraw_assistant(vcx);
            shell.read_with(vcx, |shell, cx| {
                assert_eq!(shell.route, Route::Chat, "full={full}: one click lands in the chat");
                assert_eq!(shell.state.read(cx).selected_chat.as_deref(), Some("assistant"));
            });
            assert!(
                vcx.debug_bounds("overview-mast-manager-digest").is_none(),
                "full={full}: opening the chat closes the card"
            );
        }
    }

    #[gpui::test]
    fn mast_manager_blockers_list_the_three_oldest_spaces_oldest_first(cx: &mut TestAppContext) {
        use crate::work_outline::required_actions::fixture::{NOW, request};
        use crate::work_outline::store::{WorkOutlineLoad, fixture_ids::UI, fixture_snapshot};
        let (_dir, shell, vcx) = setup(cx);
        let ids = ["s-new", "s-oldest", "s-mid", "s-old"];
        let overview = shell.update(vcx, |shell, cx| {
            shell.state.update(cx, |state, cx| {
                state.spaces = ids
                    .into_iter()
                    .map(|id| {
                        serde_json::from_value(serde_json::json!({
                            "id": id, "deviceId": "local", "path": format!("/work/{id}"),
                            "createdAt": "2026-11-01T00:00:00Z"
                        }))
                        .unwrap()
                    })
                    .collect();
                cx.notify();
            });
            shell.ensure_overview_page(cx)
        });
        overview.update(vcx, |overview, cx| {
            let loads = ids
                .into_iter()
                .zip([40_i64, 10, 30, 20])
                .map(|(id, age)| {
                    let mut snapshot = fixture_snapshot(id);
                    snapshot.user_action_requests.clear();
                    let mut newer = request(&format!("{id}-b"), id, UI, "c", &format!("{id} newer"));
                    newer.created_at = NOW + age + 5;
                    let mut oldest = request(&format!("{id}-a"), id, UI, "c", &format!("{id} oldest"));
                    oldest.created_at = NOW + age;
                    snapshot.user_action_requests.extend([newer, oldest]);
                    (id.to_string(), WorkOutlineLoad::Ready(snapshot.into()))
                })
                .collect();
            overview.set_outline_loads(loads, cx);
        });
        let blockers = overview.read_with(vcx, |overview, cx| overview.mast_manager_blockers(cx));
        let texts: Vec<_> = blockers.iter().map(|(_, text)| text.as_str()).collect();
        assert_eq!(texts, ["s-oldest oldest", "s-old oldest", "s-mid oldest"]);
    }

    #[gpui::test]
    fn fixed_full_chat_link_preserves_drafts_until_discard_then_opens_the_chat(
        cx: &mut TestAppContext,
    ) {
        let (_dir, shell, vcx) = setup(cx);
        seed_assistant(&shell, vcx);
        shell.update(vcx, |shell, cx| {
            shell.state.update(cx, |state, cx| {
                state.apply_work_outline_frame(
                    "assistant-space",
                    crate::work_outline::store::fixture_snapshot("assistant-space"),
                );
                cx.notify();
            })
        });
        let page = shell.read_with(vcx, |shell, _| shell.overview_page.clone().unwrap());
        page.update(vcx, |page, cx| {
            page.open_work_item_details(
                "assistant-space".into(),
                crate::work_outline::store::fixture_ids::API.into(),
                cx,
            )
        });
        redraw_assistant(vcx);
        let details = page.read_with(vcx, |page, _| page.work_item_details_for_test().unwrap());
        vcx.update(|window, cx| {
            details.update(cx, |details, cx| {
                details.begin_title_draft("Unsaved title", window, cx)
            })
        });
        for (button, discard) in [
            ("work-outline-confirm-cancel", false),
            ("work-outline-confirm-accept", true),
        ] {
            redraw_assistant(vcx);
            let full = vcx
                .debug_bounds("overview-assistant-full")
                .unwrap()
                .center();
            vcx.simulate_click(full, gpui::Modifiers::default());
            redraw_assistant(vcx);
            shell.read_with(vcx, |shell, cx| {
                assert_eq!(shell.route, Route::Overview);
                assert_eq!(shell.state.read(cx).selected_chat.as_deref(), Some("chat"));
            });
            let decision = vcx.debug_bounds(button).unwrap().center();
            vcx.simulate_click(decision, gpui::Modifiers::default());
            redraw_assistant(vcx);
            if discard {
                shell.read_with(vcx, |shell, cx| {
                    assert_eq!(shell.route, Route::Chat);
                    assert_eq!(
                        shell.state.read(cx).selected_chat.as_deref(),
                        Some("assistant")
                    );
                });
                page.read_with(vcx, |page, _| assert!(!page.has_work_item_details()));
            } else {
                assert!(details.read_with(vcx, |details, cx| details.has_unsaved_draft(cx)));
                shell.read_with(vcx, |shell, cx| {
                    assert_eq!(shell.route, Route::Overview);
                    assert_eq!(shell.state.read(cx).selected_chat.as_deref(), Some("chat"));
                });
            }
        }
    }

    #[gpui::test]
    fn scheduled_assistant_tracks_latest_run_and_current_card_survives_without_assistant(
        cx: &mut TestAppContext,
    ) {
        let (_dir, shell, vcx) = setup(cx);
        seed_assistant(&shell, vcx);
        shell.update(vcx, |shell, cx| {
            shell.state.update(cx, |state, cx| {
                let old = state
                    .chats
                    .iter_mut()
                    .find(|chat| chat.id == "assistant")
                    .unwrap();
                old.scheduled_task_info = Some(serde_json::from_value(serde_json::json!({
                "taskId":"briefing", "taskName":"Briefing", "runId":"old", "sessionCreatedAt":1
            })).unwrap());
                let designation = mast_proto::PersonalAssistant::for_chat(old, 0);
                let mut latest = old.clone();
                latest.id = "latest-assistant".into();
                latest
                    .scheduled_task_info
                    .as_mut()
                    .unwrap()
                    .session_created_at = Some(2);
                state.chats.push(latest);
                state
                    .personal_assistant
                    .apply(mast_proto::PersonalAssistantReply {
                        assistant: Some(designation),
                        enabled: None,
                    });
                cx.notify();
            })
        });
        redraw_assistant(vcx);
        let card = vcx.debug_bounds("overview-assistant").unwrap().center();
        vcx.simulate_click(card, gpui::Modifiers::default());
        redraw_assistant(vcx);
        shell.read_with(vcx, |shell, cx| {
            assert_eq!(
                shell.state.read(cx).selected_chat.as_deref(),
                Some("latest-assistant")
            )
        });
        assert!(vcx.debug_bounds("overview-current-session").is_none());
        shell.update(vcx, |shell, cx| {
            shell
                .state
                .update(cx, |state, cx| state.clear_personal_assistant(cx))
        });
        redraw_assistant(vcx);
        assert!(vcx.debug_bounds("overview-current-session").is_some());
        shell.update(vcx, |shell, cx| {
            shell.state.update(cx, |state, cx| {
                state.selected_chat = None;
                cx.notify();
            })
        });
        redraw_assistant(vcx);
        assert!(vcx.debug_bounds("overview-current-session").is_none());
    }
