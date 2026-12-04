use super::*;
use crate::work_outline::store::{fixture_ids, fixture_snapshot};
use mast_proto::{StandingRole, StandingRoleKind, StandingRoleState};
use mast_rpc::model_recommendations::{Confidence, RoleRecommendation};
use serde_json::json;

const SPACE: &str = "s1";

fn srm(harness: &str, model: &str) -> StandingRoleModel {
    StandingRoleModel { harness: harness.into(), model: Some(model.into()) }
}

fn with_model(model: StandingRoleModel) -> RoleModelSetting {
    RoleModelSetting { model: FieldSetting::Value(model), ..Default::default() }
}

fn set(snapshot: &mut WorkOutlineSnapshot, item: &str, role: LaunchRole, setting: RoleModelSetting) {
    snapshot
        .items
        .iter_mut()
        .find(|candidate| candidate.id == item)
        .unwrap()
        .model_defaults
        .set(role, setting);
}

fn mark_project(snapshot: &mut WorkOutlineSnapshot, item: &str) {
    snapshot.items.iter_mut().find(|candidate| candidate.id == item).unwrap().is_project = true;
}

fn catalog_model(id: &str, levels: &[ReasoningLevel], windows: &[&str]) -> Model {
    let options = if windows.is_empty() {
        json!([])
    } else {
        json!([{
            "id": "contextWindow",
            "label": "Context window",
            "choices": windows.iter().map(|w| json!({"id": w, "label": w})).collect::<Vec<_>>(),
            "defaultChoice": windows[0],
        }])
    };
    serde_json::from_value(json!({
        "id": id,
        "label": id,
        "reasoningLevels": serde_json::to_value(levels).unwrap(),
        "options": options,
    }))
    .unwrap()
}

fn loaded(catalogs: &mut ManagerModels, harness: HarnessId, models: Vec<Model>) {
    assert!(catalogs.begin_load(&None, harness, false, Instant::now()));
    catalogs.finish(&None, harness, Ok(models), Instant::now());
}

// ---- the table ----

#[test]
fn role_rows_by_scope_have_seven_on_the_space_root_and_six_elsewhere() {
    let root = role_list(true);
    assert_eq!(root, LaunchRole::ALL.to_vec());
    assert_eq!(root.len(), 7);
    let elsewhere = role_list(false);
    assert_eq!(elsewhere.len(), 6);
    assert!(!elsewhere.contains(&LaunchRole::Assistant));
}

#[test]
fn source_badges_name_item_project_space_auto_and_built_in() {
    let mut snapshot = fixture_snapshot(SPACE);
    mark_project(&mut snapshot, fixture_ids::LAUNCH);
    set(&mut snapshot, fixture_ids::LAUNCH, LaunchRole::Worker, RoleModelSetting {
        effort: FieldSetting::Value(ReasoningLevel::Low),
        ..Default::default()
    });
    set(&mut snapshot, fixture_ids::API, LaunchRole::Worker, with_model(srm("codex", "gpt-5")));
    set(&mut snapshot, fixture_ids::API_AUTH, LaunchRole::Lead, with_model(srm("claude-code", "claude-opus-5-5")));
    set(&mut snapshot, fixture_ids::API_AUTH, LaunchRole::Reviewer, RoleModelSetting {
        model: FieldSetting::Auto,
        ..Default::default()
    });

    let worker = role_row(&snapshot, fixture_ids::API_AUTH, LaunchRole::Worker);
    assert_eq!(worker.model, Cell { text: "codex, gpt-5".into(), badge: "From API".into() });
    assert_eq!(worker.effort, Cell { text: "Low".into(), badge: "From project".into() });
    assert_eq!(
        worker.window,
        Cell { text: "200K".into(), badge: "Built-in".into() },
        "the built-in window the Space row carries is not a Space setting"
    );
    let lead = role_row(&snapshot, fixture_ids::API_AUTH, LaunchRole::Lead);
    assert_eq!((lead.model.text.as_str(), lead.model.badge.as_str()), ("claude-code, claude-opus-5-5", "This item"));
    let reviewer = role_row(&snapshot, fixture_ids::API_AUTH, LaunchRole::Reviewer);
    assert_eq!(
        (reviewer.model.text.as_str(), reviewer.model.badge.as_str()),
        ("claude-code, claude-sonnet-5-5", "Built-in"),
        "a stored Auto takes the next level up until a router chooses"
    );
    let verifier = role_row(&snapshot, fixture_ids::API_AUTH, LaunchRole::Verifier);
    assert_eq!((verifier.model.text.as_str(), verifier.model.badge.as_str()), ("claude-code, claude-sonnet-5-5", "Built-in"));
    assert_eq!((verifier.effort.text.as_str(), verifier.effort.badge.as_str()), ("Default", "Built-in"));
    let manager = role_row(&snapshot, fixture_ids::API_AUTH, LaunchRole::Manager);
    assert_eq!(manager.model.text, "claude-code, claude-opus-5-5");
    let coordinator = role_row(&snapshot, fixture_ids::API_AUTH, LaunchRole::Coordinator);
    assert_eq!(coordinator.model.text, "Same as its chat");

    let on_project = role_row(&snapshot, fixture_ids::LAUNCH, LaunchRole::Worker);
    assert_eq!(on_project.effort.badge, "Project", "a project reads its own level as Project");
    let on_root = role_row(&snapshot, SPACE_ROOT_ITEM_ID, LaunchRole::Worker);
    assert_eq!(on_root.effort.badge, "Built-in");
    assert_eq!(on_root.window.badge, "Built-in");
}

#[test]
fn inherit_label_names_the_next_level_up() {
    let mut snapshot = fixture_snapshot(SPACE);
    mark_project(&mut snapshot, fixture_ids::LAUNCH);
    set(&mut snapshot, fixture_ids::LAUNCH, LaunchRole::Worker, RoleModelSetting {
        effort: FieldSetting::Value(ReasoningLevel::Low),
        ..Default::default()
    });
    set(&mut snapshot, fixture_ids::API, LaunchRole::Worker, with_model(srm("codex", "gpt-5")));
    set(&mut snapshot, fixture_ids::API, LaunchRole::Reviewer, RoleModelSetting {
        model: FieldSetting::Auto,
        ..Default::default()
    });
    let label = |item: &str, role, field| inherit_label(&snapshot, item, role, field);
    assert_eq!(label(SPACE_ROOT_ITEM_ID, LaunchRole::Worker, Field::Model), "Inherit: Built-in");
    assert_eq!(label(SPACE_ROOT_ITEM_ID, LaunchRole::Worker, Field::Window), "Inherit: Built-in");
    assert_eq!(label(fixture_ids::API_AUTH, LaunchRole::Worker, Field::Model), "Inherit: codex, gpt-5 \u{b7} From API");
    assert_eq!(label(fixture_ids::API_AUTH, LaunchRole::Worker, Field::Effort), "Inherit: Low \u{b7} From project");
    assert_eq!(label(fixture_ids::API_AUTH, LaunchRole::Worker, Field::Window), "Inherit: Built-in");
    assert_eq!(label(fixture_ids::API_AUTH, LaunchRole::Reviewer, Field::Model), "Inherit: Built-in", "Auto above falls through");
    assert_eq!(
        label(fixture_ids::LAUNCH, LaunchRole::Worker, Field::Effort),
        "Inherit: Built-in",
        "layer 0 is the level being edited, so a project inherits only from the Space"
    );
}

#[test]
fn custom_count_counts_roles_with_a_setting_at_this_level() {
    let mut snapshot = fixture_snapshot(SPACE);
    assert_eq!(count_custom(&snapshot, SPACE_ROOT_ITEM_ID, true), 0, "the default window is not a custom setting");
    set(&mut snapshot, fixture_ids::API, LaunchRole::Worker, with_model(srm("codex", "gpt-5")));
    set(&mut snapshot, fixture_ids::API, LaunchRole::Lead, RoleModelSetting {
        effort: FieldSetting::Value(ReasoningLevel::High),
        ..Default::default()
    });
    assert_eq!(count_custom(&snapshot, fixture_ids::API, false), 2);
    assert_eq!(count_custom(&snapshot, fixture_ids::UI, false), 0);
    snapshot.space_settings.manager_default_model = Some("claude-haiku-5-5".into());
    assert_eq!(count_custom(&snapshot, SPACE_ROOT_ITEM_ID, true), 1);
}

#[test]
fn current_setting_reads_the_composed_layer_for_a_project_worker_model_a_space_worker_model_and_a_space_worker_window() {
    let mut snapshot = fixture_snapshot(SPACE);
    mark_project(&mut snapshot, fixture_ids::LAUNCH);
    snapshot.standing_roles.push(StandingRole {
        id: "r".into(),
        role: StandingRoleKind::Manager,
        scope_item_id: fixture_ids::LAUNCH.into(),
        current_chat_id: None,
        chain: Vec::new(),
        fallback_chain: Vec::new(),
        state: StandingRoleState::Idle,
        worker_model: Some(srm("codex", "gpt-5")),
        read_only: None,
        disabled_at_ms: None,
    });
    let project = current_setting(&snapshot, fixture_ids::LAUNCH, LaunchRole::Worker).unwrap();
    assert_eq!(project.model, FieldSetting::Value(srm("codex", "gpt-5")), "the Manager's workerModel is the project's Worker model");

    snapshot.space_settings.worker_default_model = Some("claude-haiku-5-5".into());
    snapshot.space_settings.worker_context_window = Some(128_000);
    let space = current_setting(&snapshot, SPACE_ROOT_ITEM_ID, LaunchRole::Worker).unwrap();
    assert_eq!(space.model, FieldSetting::Value(srm("claude-code", "claude-haiku-5-5")));
    assert_eq!(space.context_window, FieldSetting::Value(128_000));
    let manager = current_setting(&snapshot, SPACE_ROOT_ITEM_ID, LaunchRole::Manager).unwrap();
    assert!(manager.model.is_inherit() && manager.context_window.is_inherit(), "the Worker's legacy cells are not the Manager's");

    assert_eq!(current_setting(&snapshot, "w-gone", LaunchRole::Worker), None, "an item that is gone has no layer 0 of its own");
}

// ---- the write ----

#[test]
fn the_editor_sends_only_touched_fields_and_nothing_when_unchanged() {
    let opened = RoleModelSetting {
        model: FieldSetting::Value(srm("claude-code", "claude-opus-5-5")),
        effort: FieldSetting::Value(ReasoningLevel::Low),
        ..Default::default()
    };
    let mut draft = Draft::from_setting(&opened);
    assert!(PatchFields::from_draft(&opened, &draft).is_empty(), "no touched field: nothing is sent");

    draft.effort = FieldSetting::Value(ReasoningLevel::High);
    let patch = PatchFields::from_draft(&opened, &draft);
    assert_eq!((patch.model.clone(), patch.window.clone()), (None, None));
    assert_eq!(patch.effort, Some(FieldSetting::Value(ReasoningLevel::High)));
    let wire = serde_json::to_value(patch.to_params(SPACE, Some(fixture_ids::API), LaunchRole::Worker, "op-1".into())).unwrap();
    assert_eq!(wire["spaceId"], SPACE);
    assert_eq!(wire["workItemId"], fixture_ids::API);
    assert_eq!(wire["role"], "worker");
    assert_eq!(wire["effort"], json!({"value": "high"}));
    assert_eq!(wire["operationId"], "op-1");
    for absent in ["model", "contextWindow", "dismissed"] {
        assert!(wire.get(absent).is_none(), "{absent} is left to the host");
    }

    draft.model = FieldSetting::Inherit;
    let patch = PatchFields::from_draft(&opened, &draft);
    assert_eq!(patch.model, Some(FieldSetting::Inherit), "Inherit clears the field");
    let wire = serde_json::to_value(patch.to_params(SPACE, None, LaunchRole::Manager, "op-2".into())).unwrap();
    assert_eq!(wire["model"], "inherit");
    assert!(wire.get("workItemId").is_none(), "the Space root sends no work item");
}

#[test]
fn a_remote_change_to_an_untouched_field_survives_a_save() {
    let opened = with_model(srm("claude-code", "claude-opus-5-5"));
    let mut draft = Draft::from_setting(&opened);
    draft.model = FieldSetting::Value(srm("claude-code", "claude-haiku-5-5"));
    // Another device sets Effort while this editor is open.
    let mut host = opened.clone();
    host.effort = FieldSetting::Value(ReasoningLevel::Max);

    let patch = PatchFields::from_draft(&opened, &draft);
    assert_eq!(patch.effort, None, "an untouched field is not compared with the newest stored value");
    if let Some(model) = &patch.model {
        host.model = model.clone();
    }
    if let Some(effort) = &patch.effort {
        host.effort = effort.clone();
    }
    assert_eq!(host.model, FieldSetting::Value(srm("claude-code", "claude-haiku-5-5")));
    assert_eq!(host.effort, FieldSetting::Value(ReasoningLevel::Max));
}

#[test]
fn a_save_keeps_one_operation_id_for_the_same_inputs_across_facade_retries_and_a_user_retry_after_a_transport_failure() {
    let patch = PatchFields {
        model: Some(FieldSetting::Value(srm("claude-code", "claude-haiku-5-5"))),
        effort: None,
        window: None,
        dismissed: FieldPatch::Unchanged,
    };
    let inputs = patch.inputs(SPACE, Some(fixture_ids::API), LaunchRole::Worker);
    assert_eq!(inputs, patch.inputs(SPACE, Some(fixture_ids::API), LaunchRole::Worker), "the facade retries the same serialized request");
    assert!(inputs.contains("\"operationId\":\"\""), "the id is left out of the inputs");

    let mut op = RoleOp::default();
    let first = op.begin(OpKind::Save, &inputs).unwrap();
    op.finish(OpKind::Save, Outcome::Transport);
    assert!(op.transport_failed, "the popover shows Couldn't reach the host with a Retry");
    let retry = op.begin(OpKind::Save, &inputs).unwrap();
    assert_eq!(first, retry, "the user's retry re-sends the same operation id");
    assert!(!op.transport_failed);
    op.finish(OpKind::Save, Outcome::Transport);
    assert_eq!(op.begin(OpKind::Save, &inputs).unwrap(), first, "and again");
}

#[test]
fn a_changed_draft_or_a_definitive_error_gets_a_new_operation_id() {
    let mut op = RoleOp::default();
    let first = op.begin(OpKind::Save, "inputs-a").unwrap();
    op.finish(OpKind::Save, Outcome::Transport);
    let changed = op.begin(OpKind::Save, "inputs-b").unwrap();
    assert_ne!(first, changed, "a changed draft is a different request");
    op.finish(OpKind::Save, Outcome::Definitive);
    let after_error = op.begin(OpKind::Save, "inputs-b").unwrap();
    assert_ne!(changed, after_error, "a definitive error resets the slot");
}

#[test]
fn the_same_edit_repeated_after_a_success_gets_a_new_operation_id() {
    for kind in [OpKind::Save, OpKind::Accept, OpKind::Dismiss, OpKind::Undo] {
        let mut op = RoleOp::default();
        let first = op.begin(kind, "same-inputs").unwrap();
        op.finish(kind, Outcome::Done);
        let second = op.begin(kind, "same-inputs").unwrap();
        assert_ne!(first, second, "{kind:?}: a later identical edit must not replay the earlier id");
    }
    let mut op = RoleOp::default();
    let save = op.begin(OpKind::Save, "x").unwrap();
    op.finish(OpKind::Save, Outcome::Transport);
    let undo = op.begin(OpKind::Undo, "x").unwrap();
    assert_ne!(save, undo, "Undo has its own slot");
}

#[test]
fn a_second_save_accept_dismiss_or_undo_on_the_same_role_is_ignored_while_one_is_in_flight() {
    for first in [OpKind::Save, OpKind::Accept, OpKind::Dismiss, OpKind::Undo] {
        let mut op = RoleOp::default();
        assert!(op.begin(first, "a").is_some());
        for second in [OpKind::Save, OpKind::Accept, OpKind::Dismiss, OpKind::Undo] {
            assert!(op.begin(second, "b").is_none(), "{second:?} while {first:?} is in flight");
        }
        op.finish(first, Outcome::Done);
        assert!(op.begin(OpKind::Save, "c").is_some());
    }
    let mut roles: HashMap<(String, LaunchRole), RoleOp> = HashMap::new();
    assert!(roles.entry(("w".into(), LaunchRole::Worker)).or_default().begin(OpKind::Save, "a").is_some());
    assert!(
        roles.entry(("w".into(), LaunchRole::Reviewer)).or_default().begin(OpKind::Save, "a").is_some(),
        "different roles stay independent"
    );
}

// ---- choices ----

#[test]
fn window_choices_are_accepted_sizes_narrowed_to_the_models_listed_choices() {
    assert_eq!(window_choices(None), WORKER_CONTEXT_WINDOW_SIZES.to_vec());
    let bare = catalog_model("m", &[], &[]);
    assert_eq!(window_choices(Some(&bare)), WORKER_CONTEXT_WINDOW_SIZES.to_vec(), "a model that lists none offers every accepted size");
    let listed = catalog_model("m", &[], &["128000", "272000", "1000000"]);
    assert_eq!(window_choices(Some(&listed)), vec![128_000, 272_000], "1M is listed but not accepted");
    let spelled = catalog_model("m", &[], &["200k", "1m"]);
    assert_eq!(window_choices(Some(&spelled)), vec![200_000]);
    assert_eq!(window_label(272_000), "272K");
    assert_eq!(window_label(1_000_000), "1M");

    let snapshot = fixture_snapshot(SPACE);
    assert!(!role_row(&snapshot, SPACE_ROOT_ITEM_ID, LaunchRole::Worker).window.text.contains("Codex only"));
}

#[test]
fn window_cell_has_no_codex_only_tag() {
    let snapshot = fixture_snapshot(SPACE);
    for role in [LaunchRole::Worker, LaunchRole::Reviewer, LaunchRole::Manager] {
        let window = role_row(&snapshot, SPACE_ROOT_ITEM_ID, role).window;
        assert!(!window.text.contains("Codex"), "{role:?} window reads {:?}", window.text);
    }
}

#[test]
fn a_harness_whose_model_lists_no_window_reads_not_set_on_that_harness() {
    let mut catalogs = ManagerModels::default();
    loaded(&mut catalogs, HarnessId::ClaudeCode, vec![catalog_model("wide", &[], &["200k", "1m"]), catalog_model("bare", &[], &[])]);
    let model = |name: &str| StandingRoleModel { harness: "claude-code".into(), model: Some(name.into()) };
    assert_eq!(window_unavailable(&catalogs, &None, Some(&model("bare"))), Some(HarnessId::ClaudeCode));
    assert_eq!(window_unavailable(&catalogs, &None, Some(&model("wide"))), None, "a listed window is editable");
    assert_eq!(window_unavailable(&catalogs, &None, Some(&model("missing"))), None, "an unlisted model says nothing");
    assert_eq!(window_unavailable(&ManagerModels::default(), &None, Some(&model("bare"))), None, "an unloaded catalog says nothing");
    assert_eq!(window_unavailable(&catalogs, &None, None), None);
}

#[cfg(feature = "snapshot")]
#[test]
fn the_preview_catalog_offers_only_the_current_claude_models() {
    let ids: Vec<String> = preview_catalog().into_iter().map(|model| model.id).collect();
    assert_eq!(ids, ["claude-opus-5-5", "claude-sonnet-5-5", "claude-haiku-5-5"]);
}

#[test]
fn effort_choices_come_from_the_models_own_ladder() {
    let own = catalog_model("m", &[ReasoningLevel::Low, ReasoningLevel::High], &[]);
    assert_eq!(effort_choices(Some(&own), &[ReasoningLevel::Medium]), vec![ReasoningLevel::Low, ReasoningLevel::High]);
    let none = catalog_model("m", &[], &[]);
    assert_eq!(effort_choices(Some(&none), &[ReasoningLevel::Medium]), vec![ReasoningLevel::Medium], "no ladder: the harness's");
    assert!(effort_choices(None, &[]).is_empty());
    assert!(!effort_choices(Some(&own), &[]).contains(&ReasoningLevel::XHigh), "a level the model does not offer is not listed");
}

#[test]
fn a_model_with_no_ladder_falls_back_to_the_harness_levels() {
    let ladder = vec![ReasoningLevel::Low, ReasoningLevel::Medium, ReasoningLevel::High];
    let mut levels = HarnessLevels::default();
    assert!(levels.begin(&None, false));
    assert!(!levels.begin(&None, true), "a load in flight is left alone");
    levels.finish(&None, Ok(vec![(HarnessId::ClaudeCode, ladder.clone()), (HarnessId::Codex, vec![ReasoningLevel::Max])]));
    assert!(!levels.begin(&None, false), "a loaded list is not loaded again");

    let mut catalogs = ManagerModels::default();
    loaded(
        &mut catalogs,
        HarnessId::ClaudeCode,
        vec![catalog_model("bare", &[], &[]), catalog_model("own", &[ReasoningLevel::Low, ReasoningLevel::XHigh], &[])],
    );
    let offered = |catalogs: &ManagerModels, levels: &HarnessLevels, harness: &str, model: &str| {
        editor_effort_choices(catalogs, levels, &None, Some(&srm(harness, model)), HarnessId::ClaudeCode)
    };
    assert_eq!(offered(&catalogs, &levels, "claude-code", "bare"), ladder, "no ladder of its own: the harness's");
    assert_eq!(
        offered(&catalogs, &levels, "claude-code", "own"),
        vec![ReasoningLevel::Low, ReasoningLevel::XHigh],
        "a model's own ladder wins"
    );
    assert_eq!(offered(&catalogs, &levels, "codex", "gpt-5"), vec![ReasoningLevel::Max], "the model's own harness supplies the fallback");

    let unloaded = ManagerModels::default();
    assert_eq!(offered(&unloaded, &levels, "claude-code", "bare"), ladder, "an unloaded catalog still offers the harness's");
    assert_eq!(
        editor_effort_choices(&unloaded, &levels, &None, None, HarnessId::ClaudeCode),
        ladder,
        "no resolved model: the harness being viewed"
    );

    let mut failed = HarnessLevels::default();
    assert!(failed.begin(&None, false));
    failed.finish(&None, Err("offline".into()));
    assert!(offered(&catalogs, &failed, "claude-code", "bare").is_empty(), "a failed harness list offers nothing extra");
    assert!(!failed.begin(&None, false), "a failure is not retried by drawing again");
    assert!(failed.begin(&None, true), "Reload and Retry load again");
    assert!(offered(&catalogs, &HarnessLevels::default(), "claude-code", "bare").is_empty());
    assert!(HarnessLevels::default().levels(&Some("other".into()), HarnessId::ClaudeCode).is_empty(), "levels are per device");
}

#[test]
fn a_model_value_needs_a_loaded_catalog_but_inherit_and_auto_do_not() {
    let mut catalogs = ManagerModels::default();
    let value = FieldSetting::Value(srm("claude-code", "claude-sonnet-5-5"));
    assert!(validate_model(&catalogs, &None, &FieldSetting::Inherit).is_ok());
    assert!(validate_model(&catalogs, &None, &FieldSetting::Auto).is_ok());
    assert!(validate_model(&catalogs, &None, &value).unwrap_err().contains("loading"));
    let harness_default = FieldSetting::Value(StandingRoleModel { harness: "claude-code".into(), model: None });
    assert!(validate_model(&catalogs, &None, &harness_default).is_ok(), "a harness's own default names no id to check");

    loaded(&mut catalogs, HarnessId::ClaudeCode, vec![catalog_model("claude-sonnet-5-5", &[], &[])]);
    assert!(validate_model(&catalogs, &None, &value).is_ok());
    let unlisted = FieldSetting::Value(srm("claude-code", "claude-sonet-5-5"));
    assert!(validate_model(&catalogs, &None, &unlisted).unwrap_err().contains("not a Claude Code model"));

    let mut empty = ManagerModels::default();
    loaded(&mut empty, HarnessId::ClaudeCode, Vec::new());
    assert!(validate_model(&empty, &None, &value).unwrap_err().contains("No Claude Code models"));

    let mut failed = ManagerModels::default();
    assert!(failed.begin_load(&None, HarnessId::ClaudeCode, false, Instant::now()));
    failed.finish(&None, HarnessId::ClaudeCode, Err("offline".into()), Instant::now());
    assert!(validate_model(&failed, &None, &value).unwrap_err().contains("offline"));
}

#[test]
fn a_catalog_error_offers_retry_and_reload_reloads() {
    let mut catalogs = ManagerModels::default();
    let harness = HarnessId::ClaudeCode;
    assert!(catalogs.begin_load(&None, harness, false, Instant::now()));
    catalogs.finish(&None, harness, Err("offline".into()), Instant::now());
    assert_eq!(catalogs.state(&None, harness), Some(&CatalogState::Failed("offline".into())));
    assert!(!catalogs.begin_load(&None, harness, false, Instant::now()), "drawing again does not retry");
    assert!(catalogs.begin_reload(&None, harness), "Retry runs the same reload");
    assert_eq!(catalogs.state(&None, harness), Some(&CatalogState::Loading));
    assert!(!catalogs.begin_reload(&None, harness), "a load already in flight is left alone");
    catalogs.finish(&None, harness, Ok(vec![catalog_model("m", &[], &[])]), Instant::now());
    assert!(catalogs.models(&None, harness).is_some());
    assert!(catalogs.begin_reload(&None, harness), "Reload loads again even when the list is fine");
}

#[test]
fn auto_is_disabled_while_the_router_is_not_wired() {
    const { assert!(!AUTO_SELECTABLE) };
    let modes = mode_choices(&FieldSetting::<u64>::Inherit, "Inherit: Built-in".into(), AUTO_SELECTABLE);
    assert_eq!((modes[0].key, modes[0].enabled, modes[0].selected), ("inherit", true, true));
    assert_eq!((modes[1].key, modes[1].enabled, modes[1].selected), ("auto", false, false));
    // An Auto another device stored still shows, and can be left for Inherit or a value.
    let stored = mode_choices(&FieldSetting::<u64>::Auto, "Inherit: Built-in".into(), AUTO_SELECTABLE);
    assert!(stored[1].selected && !stored[1].enabled && stored[0].enabled && !stored[0].selected);
    assert!(mode_choices(&FieldSetting::<u64>::Inherit, String::new(), true)[1].enabled);
    assert!(AUTO_UNAVAILABLE.contains("router"));
}

#[test]
fn editors_are_read_only_without_the_capability_and_for_archived_items() {
    assert_eq!(editability(false, true), Editability::Editable);
    assert_eq!(editability(false, false), Editability::Unsupported);
    assert_eq!(editability(true, true), Editability::Archived);
    assert_eq!(editability(true, false), Editability::Archived, "an archived item is read-only whatever the host");
    assert!(Editability::Editable.note().is_none());
    assert!(Editability::Archived.note().unwrap().contains("archived"));
    assert!(Editability::Unsupported.note().is_some());
}

// ---- the editor's lifetime ----

#[test]
fn opening_another_roles_popover_or_selecting_another_item_discards_the_draft() {
    let mut state = ModelsState::default();
    state.sync_scope(fixture_ids::API);
    let opened = RoleModelSetting::default();
    let editor = |role| Editor {
        role,
        focus: Field::Model,
        opened: opened.clone(),
        draft: Draft::from_setting(&opened),
        harness: HarnessId::ClaudeCode,
        error: None,
    };
    state.editor = Some(editor(LaunchRole::Worker));
    state.flows.reply_ok(LaunchRole::Worker, UndoRecord { text: "t", delta: Delta::capture(&opened, &PatchFields::from_draft(&opened, &Draft::from_setting(&opened))) });
    state.sync_scope(fixture_ids::API);
    assert!(state.editor.is_some(), "the same item keeps its editor across snapshot updates");
    state.editor = Some(editor(LaunchRole::Reviewer));
    assert_eq!(state.editor.as_ref().map(|e| e.role), Some(LaunchRole::Reviewer), "one editor per item: another role's replaces it");
    state.sync_scope(fixture_ids::UI);
    assert!(state.editor.is_none());
    assert!(state.flows.waiting_roles().is_empty(), "the toast and its waits are dropped");
}

// ---- suggestions, undo and dismiss ----

fn accepted(model: StandingRoleModel) -> PatchFields {
    PatchFields { model: Some(FieldSetting::Value(model)), effort: None, window: None, dismissed: FieldPatch::Unchanged }
}

fn record_for(current: &RoleModelSetting, patch: &PatchFields) -> UndoRecord {
    UndoRecord { text: "Accepted", delta: Delta::capture(current, patch) }
}

#[test]
fn accept_writes_one_mutation_at_the_viewed_scope() {
    let suggestion = Suggestion {
        model: Some(srm("claude-code", "claude-haiku-5-5")),
        effort: Some(ReasoningLevel::Low),
        window: Some(128_000),
        fingerprint: "fp".into(),
        why: "because".into(),
        from_all_projects: false,
    };
    let patch = suggestion.patch();
    assert_eq!(patch.model, Some(FieldSetting::Value(srm("claude-code", "claude-haiku-5-5"))));
    assert_eq!(patch.effort, Some(FieldSetting::Value(ReasoningLevel::Low)));
    assert_eq!(patch.window, Some(FieldSetting::Value(128_000)), "every suggested field counts as touched");
    assert!(patch.dismissed.is_unchanged());
    let at_item = serde_json::to_value(patch.to_params(SPACE, Some(fixture_ids::UI), LaunchRole::Reviewer, "op".into())).unwrap();
    assert_eq!(at_item["workItemId"], fixture_ids::UI);
    assert_eq!(at_item["role"], "reviewer");
    let at_root = serde_json::to_value(patch.to_params(SPACE, None, LaunchRole::Reviewer, "op".into())).unwrap();
    assert!(at_root.get("workItemId").is_none());
    assert_eq!(suggestion.text(), "claude-code, claude-haiku-5-5 \u{b7} Low \u{b7} 128K");
}

#[test]
fn the_undo_toast_appears_only_after_the_reply_and_a_snapshot_showing_the_new_value() {
    let before = RoleModelSetting::default();
    let patch = accepted(srm("claude-code", "claude-haiku-5-5"));
    let after = with_model(srm("claude-code", "claude-haiku-5-5"));
    let mut flows = UndoFlows::default();
    assert!(flows.toast().is_none() && flows.note(LaunchRole::Worker).is_none(), "nothing before the reply");

    flows.reply_ok(LaunchRole::Worker, record_for(&before, &patch));
    assert!(flows.toast().is_none(), "the reply alone is not enough");
    assert_eq!(flows.note(LaunchRole::Worker), Some("Saving\u{2026}"));
    assert_eq!(flows.observe(LaunchRole::Worker, Some(&before)), None, "a lagging snapshot never offers Undo");
    assert!(flows.toast().is_none());
    assert_eq!(flows.click_undo(LaunchRole::Worker, Some(&before)), UndoClick::Ignored, "no Undo while waiting");

    assert!(flows.observe(LaunchRole::Worker, Some(&after)).is_some());
    let (role, flow) = flows.toast().unwrap();
    assert_eq!(role, LaunchRole::Worker);
    assert!(matches!(flow, UndoFlow::Offered { state: OfferState::Ready, .. }));
    assert!(flows.note(LaunchRole::Worker).is_none());
}

#[test]
fn a_snapshot_that_never_shows_the_new_value_ends_saving_after_about_five_seconds_with_no_undo() {
    assert_eq!(SNAPSHOT_WAIT, Duration::from_secs(5));
    let before = RoleModelSetting::default();
    let mut flows = UndoFlows::default();
    let wait = flows.reply_ok(LaunchRole::Worker, record_for(&before, &accepted(srm("claude-code", "claude-haiku-5-5"))));
    assert_eq!(flows.observe(LaunchRole::Worker, Some(&before)), None);
    assert_eq!(flows.wait_expired(wait + 100), None, "a stale timer does nothing");
    assert!(flows.wait_expired(wait).is_some());
    assert_eq!(flows.note(LaunchRole::Worker), Some("Saved"));
    assert!(flows.toast().is_none(), "no Undo");
    assert_eq!(flows.click_undo(LaunchRole::Worker, Some(&before)), UndoClick::Ignored);
    assert!(flows.waiting_roles().is_empty());
    assert!(flows.wait_expired(wait).is_none(), "the wait ends once");
}

#[test]
fn undo_restores_the_previous_fields_with_a_new_operation_id() {
    let before = RoleModelSetting {
        model: FieldSetting::Value(srm("claude-code", "claude-opus-5-5")),
        ..Default::default()
    };
    let patch = PatchFields {
        model: Some(FieldSetting::Value(srm("claude-code", "claude-haiku-5-5"))),
        effort: Some(FieldSetting::Value(ReasoningLevel::Low)),
        window: None,
        dismissed: FieldPatch::Unchanged,
    };
    let delta = Delta::capture(&before, &patch);
    let restore = delta.restore();
    assert_eq!(restore.model, Some(FieldSetting::Value(srm("claude-code", "claude-opus-5-5"))));
    assert_eq!(restore.effort, Some(FieldSetting::Inherit), "an unset field is restored by clearing it");
    assert_eq!(restore.window, None, "an untouched field is left alone");

    let mut op = RoleOp::default();
    let accept = op.begin(OpKind::Accept, &patch.inputs(SPACE, Some("w"), LaunchRole::Worker)).unwrap();
    op.finish(OpKind::Accept, Outcome::Done);
    let undo = op.begin(OpKind::Undo, &restore.inputs(SPACE, Some("w"), LaunchRole::Worker)).unwrap();
    assert_ne!(accept, undo);
}

#[test]
fn undo_is_refused_when_the_field_was_edited_elsewhere_the_role_was_cleared_or_the_item_is_gone() {
    let before = RoleModelSetting::default();
    let patch = accepted(srm("claude-code", "claude-haiku-5-5"));
    let after = with_model(srm("claude-code", "claude-haiku-5-5"));
    let offered = || {
        let mut flows = UndoFlows::default();
        flows.reply_ok(LaunchRole::Worker, record_for(&before, &patch));
        assert!(flows.observe(LaunchRole::Worker, Some(&after)).is_some());
        flows
    };
    let edited_elsewhere = with_model(srm("codex", "gpt-5"));
    for (label, current) in [("edited elsewhere", Some(&edited_elsewhere)), ("role cleared", Some(&before)), ("item gone", None)] {
        let mut flows = offered();
        assert!(matches!(flows.click_undo(LaunchRole::Worker, current), UndoClick::Refused { .. }), "{label}");
        match flows.toast() {
            Some((_, UndoFlow::Notice { text, .. })) => assert_eq!(text, UNDO_REFUSED, "{label}"),
            other => panic!("{label}: expected the refusal notice, got {other:?}"),
        }
    }
    let mut flows = offered();
    assert!(matches!(flows.click_undo(LaunchRole::Worker, Some(&after)), UndoClick::Send(_)), "unchanged: Undo goes ahead");
}

#[test]
fn a_double_click_on_undo_sends_once() {
    let before = RoleModelSetting::default();
    let patch = accepted(srm("claude-code", "claude-haiku-5-5"));
    let after = with_model(srm("claude-code", "claude-haiku-5-5"));
    let mut flows = UndoFlows::default();
    flows.reply_ok(LaunchRole::Worker, record_for(&before, &patch));
    flows.observe(LaunchRole::Worker, Some(&after));
    assert!(matches!(flows.click_undo(LaunchRole::Worker, Some(&after)), UndoClick::Send(_)));
    assert_eq!(flows.click_undo(LaunchRole::Worker, Some(&after)), UndoClick::Ignored, "the button is spent after one click");
    // A transport failure re-arms it, so the user's retry reuses the operation id.
    assert_eq!(flows.undo_failed(LaunchRole::Worker, true, "Couldn't reach the host".into()), None);
    assert!(matches!(flows.click_undo(LaunchRole::Worker, Some(&after)), UndoClick::Send(_)));
    flows.undo_done(LaunchRole::Worker);
    assert!(flows.toast().is_none());
}

#[test]
fn the_toast_expires_and_is_dropped_on_item_switch() {
    assert_eq!(TOAST_LIFETIME, Duration::from_secs(6));
    let before = RoleModelSetting::default();
    let after = with_model(srm("claude-code", "claude-haiku-5-5"));
    let mut flows = UndoFlows::default();
    flows.reply_ok(LaunchRole::Worker, record_for(&before, &accepted(srm("claude-code", "claude-haiku-5-5"))));
    let seq = flows.observe(LaunchRole::Worker, Some(&after)).unwrap();
    assert!(!flows.expire(seq + 1), "another timer's id does not expire it");
    assert!(flows.toast().is_some());
    assert!(flows.expire(seq));
    assert!(flows.toast().is_none());

    let mut state = ModelsState::default();
    state.sync_scope(fixture_ids::API);
    state.flows.reply_ok(LaunchRole::Worker, record_for(&before, &accepted(srm("claude-code", "claude-haiku-5-5"))));
    state.flows.observe(LaunchRole::Worker, Some(&after));
    assert!(state.flows.toast().is_some());
    state.sync_scope(fixture_ids::UI);
    assert!(state.flows.toast().is_none());
}

#[test]
fn dismiss_writes_the_fingerprint_and_undo_clears_it() {
    let current = RoleModelSetting::default();
    let patch = PatchFields { model: None, effort: None, window: None, dismissed: FieldPatch::Set("fp-1".into()) };
    let delta = Delta::capture(&current, &patch);
    assert_eq!(delta.dismissed, Some(Change { before: None, after: Some("fp-1".into()) }));
    assert!(delta.model.is_none() && delta.effort.is_none() && delta.window.is_none());
    let wire = serde_json::to_value(patch.to_params(SPACE, Some("w"), LaunchRole::Worker, "op".into())).unwrap();
    assert_eq!(wire["dismissed"], "fp-1");
    assert!(wire.get("model").is_none());

    let dismissed = RoleModelSetting { dismissed: Some("fp-1".into()), ..Default::default() };
    assert!(delta.applied(&dismissed));
    assert!(!delta.applied(&current));
    let restore = delta.restore();
    assert_eq!(restore.dismissed, FieldPatch::Clear);
    let wire = serde_json::to_value(restore.to_params(SPACE, Some("w"), LaunchRole::Worker, "op".into())).unwrap();
    assert_eq!(wire.get("dismissed"), Some(&serde_json::Value::Null), "null clears the stored fingerprint");

    let earlier = RoleModelSetting { dismissed: Some("fp-0".into()), ..Default::default() };
    assert_eq!(Delta::capture(&earlier, &patch).restore().dismissed, FieldPatch::Set("fp-0".into()));
    assert!(Delta::capture(&dismissed, &patch).is_noop(), "dismissing what is already dismissed changes nothing");
}

#[test]
fn dismiss_hides_a_suggestion_until_its_fingerprint_changes() {
    let suggestion = |fingerprint: &str| Suggestion {
        model: None,
        effort: Some(ReasoningLevel::Low),
        window: None,
        fingerprint: fingerprint.into(),
        why: String::new(),
        from_all_projects: false,
    };
    assert!(suggestion_visible(None, &suggestion("a")));
    assert!(!suggestion_visible(Some("a"), &suggestion("a")));
    assert!(suggestion_visible(Some("a"), &suggestion("b")), "a new fingerprint shows again");
}

#[test]
fn the_stub_source_reports_collecting_and_shows_no_accept() {
    let scope = SuggestionScope { space_id: SPACE.into(), item_id: None };
    for role in LaunchRole::ALL {
        match CollectingSuggestions.suggestion(&scope, role) {
            SuggestionState::Collecting { have, need } => assert!(have < need, "{role:?}"),
            other => panic!("{role:?}: the production source only collects, got {other:?}"),
        }
    }
    let fixture = FixtureSuggestions(HashMap::from([(
        LaunchRole::Worker,
        Suggestion {
            model: None,
            effort: Some(ReasoningLevel::Low),
            window: None,
            fingerprint: "f".into(),
            why: String::new(),
            from_all_projects: false,
        },
    )]));
    assert!(matches!(fixture.suggestion(&scope, LaunchRole::Worker), SuggestionState::Suggested(_)));
    assert!(matches!(fixture.suggestion(&scope, LaunchRole::Lead), SuggestionState::None));
}

fn engine_reply(role: LaunchRole, from_all_projects: bool, state: RecommendationState) -> ModelRecommendationsReply {
    ModelRecommendationsReply {
        recommendations: vec![RoleRecommendation { role, from_all_projects, state }],
        ledger_available: true,
        data_as_of: None,
        prices_synced_at: None,
    }
}

fn suggested(why: &str) -> RecommendationState {
    RecommendationState::Suggested {
        model: None,
        effort: Some(ReasoningLevel::Low),
        window: None,
        confidence: Confidence::Medium,
        fingerprint: "fp".into(),
        why: why.into(),
        runner_ups: Vec::new(),
    }
}

#[test]
fn space_scope_suggestion_shows_from_all_projects() {
    let scope = SuggestionScope { space_id: SPACE.into(), item_id: Some(fixture_ids::UI.into()) };
    let source = |from_all| EngineSuggestions {
        scope: scope.clone(),
        reply: engine_reply(LaunchRole::Worker, from_all, suggested("From all projects: 12 runs")),
    };
    let SuggestionState::Suggested(wide) = source(true).suggestion(&scope, LaunchRole::Worker) else {
        panic!("a suggestion was expected");
    };
    assert!(wide.text().contains("from all projects") && wide.why.contains("From all projects"));
    let SuggestionState::Suggested(narrow) = source(false).suggestion(&scope, LaunchRole::Worker) else {
        panic!("a suggestion was expected");
    };
    assert!(!narrow.text().contains("all projects"));
}

#[test]
fn unknown_method_from_peer_leaves_collecting() {
    let scope = SuggestionScope { space_id: SPACE.into(), item_id: None };
    // A failed fetch never replaces the source, so a fresh state keeps collecting.
    let state = ModelsState::default();
    assert_eq!(
        state.suggestions.suggestion(&scope, LaunchRole::Worker),
        SuggestionState::Collecting { have: 0, need: COLLECTING_NEED }
    );
    assert_eq!(COLLECTING_NEED, 5);
    // A reply for another scope is not shown for this one.
    let other = EngineSuggestions {
        scope: SuggestionScope { space_id: SPACE.into(), item_id: Some(fixture_ids::UI.into()) },
        reply: engine_reply(LaunchRole::Worker, false, suggested("x")),
    };
    assert!(matches!(other.suggestion(&scope, LaunchRole::Worker), SuggestionState::Collecting { .. }));
    let unknown = EngineSuggestions { scope: scope.clone(), reply: engine_reply(LaunchRole::Worker, false, RecommendationState::Unknown) };
    assert_eq!(unknown.suggestion(&scope, LaunchRole::Worker), SuggestionState::None);
}

// ---- prices ----

#[test]
fn a_model_the_synced_price_table_lacks_shows_no_price_and_an_unsynced_table_shows_none() {
    assert!(!shows_no_price(&NoPrices, "claude-code", "claude-haiku-5-5"), "an unsynced table says nothing about a model");
    assert_eq!(price_chip(&NoPrices.state()).label.to_string(), "Prices: not synced");
    let prices = FixturePrices { date: "2026-11-20".into(), priced: vec![("claude-code".into(), "claude-opus-5-5".into())] };
    assert!(!shows_no_price(&prices, "claude-code", "claude-opus-5-5"));
    assert!(shows_no_price(&prices, "claude-code", "claude-haiku-5-5"));
    assert_eq!(price_chip(&prices.state()).label.to_string(), "Prices synced 2026-11-20");
}

#[test]
fn the_refetch_button_is_offered_on_the_space_root_only() {
    const { assert!(PRICE_REFETCH_AVAILABLE) };
    assert!(refetch_visible(PRICE_REFETCH_AVAILABLE, true));
    assert!(!refetch_visible(PRICE_REFETCH_AVAILABLE, false));
    assert!(refetch_visible(true, true));
    assert!(!refetch_visible(true, false), "only the Space root can re-fetch");
}

/// A Space where nobody set the Worker defaults reads as built-in on every
/// chip, so it never looks configured; a saved Space value reads as Space.
#[test]
fn an_unset_space_worker_reads_as_built_in_and_a_saved_one_as_space() {
    let mut snapshot = fixture_snapshot(SPACE);
    let unset = role_row(&snapshot, SPACE_ROOT_ITEM_ID, LaunchRole::Worker);
    assert_eq!(
        [unset.model.badge.as_str(), unset.effort.badge.as_str(), unset.window.badge.as_str()],
        ["Built-in", "Built-in", "Built-in"]
    );
    assert_eq!(count_custom(&snapshot, SPACE_ROOT_ITEM_ID, true), 0);

    snapshot.space_settings.worker_default_model = Some("claude-haiku-5-5".into());
    snapshot.space_settings.worker_context_window = Some(500_000);
    snapshot.space_settings.role_model_defaults.set(LaunchRole::Worker, RoleModelSetting {
        effort: FieldSetting::Value(ReasoningLevel::High),
        ..Default::default()
    });
    let saved = role_row(&snapshot, SPACE_ROOT_ITEM_ID, LaunchRole::Worker);
    assert_eq!(saved.model, Cell { text: "claude-code, claude-haiku-5-5".into(), badge: "Space".into() });
    assert_eq!(saved.effort, Cell { text: "High".into(), badge: "Space".into() });
    assert_eq!(saved.window, Cell { text: "500K".into(), badge: "Space".into() });
    let below = role_row(&snapshot, fixture_ids::API_AUTH, LaunchRole::Worker);
    assert_eq!(below.window.badge, "Space");
}

/// A Space Worker window saved at the built-in size is stored in the role's
/// own cell and reads "Space", at the root and below: the label follows what
/// was saved, not the size.
#[test]
fn a_saved_built_in_space_worker_window_reads_as_space() {
    let mut snapshot = fixture_snapshot(SPACE);
    snapshot.space_settings.role_model_defaults.set(LaunchRole::Worker, RoleModelSetting {
        context_window: FieldSetting::Value(200_000),
        ..Default::default()
    });
    let saved = role_row(&snapshot, SPACE_ROOT_ITEM_ID, LaunchRole::Worker);
    assert_eq!(saved.window, Cell { text: "200K".into(), badge: "Space".into() });
    assert_eq!(role_row(&snapshot, fixture_ids::API_AUTH, LaunchRole::Worker).window.badge, "Space");
}
