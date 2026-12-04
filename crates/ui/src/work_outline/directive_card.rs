//! The Needs You card of a project's directive review (`directives:<project>`).
//!
//! The engine writes the request and is its only closer; this module only
//! draws it. Every row, label, text and timer comes from the shared
//! [`DirectivesStore`], never from the request's own fields. The card lists the
//! diff since the approved base in three groups (New, Dropped, Changed) with
//! the buttons the engine accepts per row, and a footer: Accept all and Accept
//! David's only send the explicit ids the card showed, Open diff opens the diff
//! view, Review later collapses the card and writes nothing. There is no
//! Approve, Decline or Dismiss on it. In the embedded list of an item page the
//! card is one compact line that reveals the Directives section.
//!
//! A child module of `required_actions_view`, so it uses the list's private
//! state directly.
use gpui::{AnyElement, Context, Entity, Focusable, SharedString, Subscription, Window, div, prelude::*, px};
use mast_proto::directives::{ConflictPair, DirectiveDiff};

use super::{RequiredActionsEvent, RequiredActionsList};
use crate::components::{ButtonSize, ButtonVariant};
use crate::composer::{ComposerInput, ComposerInputEvent};
use crate::theme::Theme;
use crate::work_outline::directive_rows::{self as rows, DiffRow, Group};
use crate::work_outline::directives_model::{self as model, RowAction, Side};
use crate::work_outline::directives_store::{
    BATCH_KEY, CardInfo, DirectivesEvent, DirectivesStore, Load, SurfaceLease, store_for,
};
use crate::work_outline::required_actions::{RequestScope, RequiredActionRow};

/// An open inline edit of one row.
pub(super) struct CardEdit {
    id: String,
    input: Entity<ComposerInput>,
    error: Option<String>,
    _submitted: Subscription,
}

/// One project's card on this list: the shared store, this card's lease on it,
/// and the card's own UI state.
pub(super) struct CardState {
    store: Entity<DirectivesStore>,
    lease: SurfaceLease,
    /// "Review later" folds the card to its header; nothing is written.
    collapsed: bool,
    edit: Option<CardEdit>,
    /// The capped card's body (R13), kept here so its offset survives frames.
    scroll: gpui::ScrollHandle,
    _subscriptions: Vec<Subscription>,
}

impl CardState {
    #[cfg(test)]
    pub(super) fn store(&self) -> Entity<DirectivesStore> {
        self.store.clone()
    }

    pub(super) fn collapse(&mut self) {
        self.collapsed = true;
    }

    pub(super) fn collapsed(&self) -> bool {
        self.collapsed
    }
}

/// The diff the card lists: the store's, or every pending row as new when the
/// compare call is not available.
fn effective_diff(store: &DirectivesStore, project: &str) -> DirectiveDiff {
    match store.diff() {
        Some(diff) => diff.clone(),
        None if matches!(store.load(), Load::Ready) => rows::fallback_diff(store.views(), Some(project)),
        None => DirectiveDiff::default(),
    }
}

/// Draw the card of `row`: the full card on the global list, one compact line
/// on an item page's embedded list.
pub(super) fn render(
    list: &mut RequiredActionsList,
    row: &RequiredActionRow,
    theme: &Theme,
    cx: &mut Context<RequiredActionsList>,
) -> AnyElement {
    if !list.global {
        return compact(list, row, theme, cx);
    }
    ensure(list, row, cx);
    let project = row.work_item_id.clone();
    let Some(card) = list.directive_cards.get(&project) else {
        return div().into_any_element();
    };
    let (store, collapsed, card_scroll, editing) = (
        card.store.clone(),
        card.collapsed,
        card.scroll.clone(),
        card.edit.as_ref().map(|edit| (edit.id.clone(), edit.input.clone(), edit.error.clone())),
    );
    let info = CardInfo {
        id: row.request_id.clone(),
        signature: model::card_signature_of(&row.request_id, &row.text, &row.facts),
    };
    store.update(cx, |store, cx| store.note_card(Some(info), cx));

    let (load, views, diff, base, latest, now_ms, batch_busy, batch_error, conflicts) = {
        let store = store.read(cx);
        (
            store.load().clone(),
            store.views().to_vec(),
            effective_diff(store, &project),
            store.approved_base().cloned(),
            store.latest_revision().cloned(),
            store.now_ms(),
            store.is_busy(BATCH_KEY),
            store.error(BATCH_KEY).map(str::to_owned),
            store
                .conflicts()
                .into_iter()
                .map(|pair| {
                    let key = format!("conflict:{}", model::conflict_key(pair));
                    (pair.clone(), store.note(&key).map(str::to_owned), store.error(&key).map(str::to_owned))
                })
                .collect::<Vec<(ConflictPair, Option<String>, Option<String>)>>(),
        )
    };
    let floor = model::lapse_floor(base.as_ref(), now_ms);
    let diff_rows = rows::diff_rows(&diff, &views, floor);
    let mut chips = rows::diff_chips(&diff, base.as_ref(), latest.as_ref());
    chips.dropped += rows::lapsed_unlisted(&diff, &views, floor).len();
    let title = rows::card_title(&views, base.as_ref());
    let facts = rows::facts_lines(&views, now_ms, model::card_auto_confirm_at(&row.facts));
    let all_ids = rows::shown_pending(&diff_rows, Some(&project), false);
    let user_ids = rows::shown_pending(&diff_rows, Some(&project), true);
    // An edit whose row left the diff would leave both Accept buttons disabled.
    let editing = editing.filter(|(id, _, _)| diff_rows.iter().any(|row| &row.id == id));
    if editing.is_none()
        && let Some(card) = list.directive_cards.get_mut(&project)
    {
        card.edit = None;
    }
    let is_editing = editing.is_some();
    let behavior = &theme.ui_style.behavior;
    let guided = behavior.labels == crate::ui_style::LabelMode::All;
    let compact = behavior.status_bar;
    let project_name = row.path.rsplit(" \u{203a} ").next().unwrap_or(&row.path).to_owned();
    let mut source = vec![project_name];
    if let Some(merged) = chips.merged {
        source.push(format!("{merged} hand-offs merged"));
    }
    if guided && let Some(base) = &base {
        source.push(format!("compares the set you approved at generation {} with the set now", base.generation));
    }

    // R13: the card stops at the layout's cap. The title and chips stay pinned
    // above, the buttons below, and the facts and row groups scroll between.
    let capped = crate::components::needs_card_is_capped(&card_scroll);
    let card = crate::components::needs_card_capped(
        div()
            .debug_selector({
                let selector = format!("directive-card-{project}");
                move || selector
            })
            .flex()
            .flex_col()
            .gap(px(6.0))
            .p(px(8.0))
            .rounded(px(Theme::CONTROL_RADIUS))
            .border_1()
            .border_color(theme.border),
        theme,
    );
    // The body's contents sit in one block that does not shrink, so the scroll
    // body scrolls them instead of squeezing the help card and rows.
    let mut body = div().flex_none().flex().flex_col().gap(px(6.0));
    let scroller = crate::components::needs_card_body(format!("directive-card-body-{project}"), &card_scroll, theme);
    let head = crate::components::needs_card_head(theme).child(
        div()
            .flex()
            .items_start()
            .gap(px(8.0))
            .child(
                div()
                    .flex_1()
                    .min_w_0()
                    .flex()
                    .flex_col()
                    .gap(px(2.0))
                    .when(guided, |el| {
                        el.child(rows::text("Directive review \u{00b7} FYI", 10.5, theme.text_faint))
                    })
                    .child(
                        rows::text(title, 13.5, theme.text)
                            .font_weight(gpui::FontWeight::SEMIBOLD)
                            .debug_selector({
                                let selector = format!("directive-card-title-{project}");
                                move || selector
                            }),
                    )
                    .child(rows::text(source.join(" \u{00b7} "), 10.5, theme.text_muted).debug_selector({
                        let selector = format!("directive-card-source-{project}");
                        move || selector
                    })),
            )
            .child(rows::chips_row(&chips, &format!("-{project}"), theme).flex_none()),
    );
    let agent_line = facts.agent_proposals && !compact;
    if facts.confirm.is_some() || agent_line {
        body = body.child(
            div()
                .flex()
                .flex_col()
                .gap(px(2.0))
                .px(px(6.0))
                .py(px(4.0))
                .rounded(px(Theme::CONTROL_RADIUS))
                .bg(theme.element_hover.opacity(0.5))
                .debug_selector({
                    let selector = format!("directive-card-facts-{project}");
                    move || selector
                })
                .when_some(facts.confirm.clone(), |el, line| {
                    el.child(
                        div()
                            .flex()
                            .items_center()
                            .gap(px(5.0))
                            .child(
                                crate::icons::icon(crate::icons::CLOCK_CIRCLE)
                                    .size(px(11.0))
                                    .flex_none()
                                    .text_color(theme.text_muted),
                            )
                            .child(rows::text(line, 10.5, theme.text_muted)),
                    )
                })
                .when(agent_line, |el| el.child(rows::text(rows::CardFacts::AGENT_LINE, 10.5, theme.text_muted))),
        );
    }
    match &load {
        Load::HostTooOld(note) => {
            body = body.child(
                rows::text(note.clone(), 11.0, theme.text_muted)
                    .debug_selector({
                        let selector = format!("directive-card-old-host-{project}");
                        move || selector
                    }),
            );
        }
        Load::Failed(error) if views.is_empty() => {
            body = body.child(
                rows::text(error.clone(), 11.0, theme.warning)
                    .debug_selector({
                        let selector = format!("directive-card-load-error-{project}");
                        move || selector
                    }),
            );
        }
        Load::Idle | Load::Loading if views.is_empty() => {
            body = body.child(rows::text("Loading directives\u{2026}", 11.0, theme.text_faint));
        }
        _ => {}
    }
    if collapsed {
        let expand = {
            let project = project.clone();
            cx.listener(move |this, _: &gpui::ClickEvent, _, cx| this.set_card_collapsed(&project, false, cx))
        };
        let actions = crate::components::needs_card_actions(capped, theme).child(div().flex().child(footer_button(
            format!("directive-card-expand-{project}"),
            "Review",
            ButtonVariant::Secondary,
            false,
            theme,
            expand,
        )));
        return outer(row, theme).child(card.child(head).child(scroller.child(body)).child(actions)).into_any_element();
    }
    if diff_rows.is_empty() && matches!(load, Load::Ready) {
        body = body.child(rows::text("No pending directive changes", 11.0, theme.text_muted));
    }
    // T13 may reword this Guided explainer; the text says what the card compares and what the buttons do.
    body = body.children(crate::components::help_card(
        "directive-review",
        "Directive review",
        "This compares the directives you approved at the last hand-off with the set now. Accept or Confirm keeps a row, \
         Undo or Reject drops it, and Edit changes its text. Your cited changes confirm themselves when the countdown ends; \
         agent proposals wait for you.",
        theme,
        cx,
    ));
    for group in [Group::New, Group::Changed, Group::Dropped] {
        let in_group: Vec<&DiffRow> = diff_rows.iter().filter(|row| row.group == group).collect();
        if in_group.is_empty() {
            continue;
        }
        body = body.child(
            rows::text(group.label().to_uppercase(), 10.0, group.color(theme))
                .font_weight(gpui::FontWeight::SEMIBOLD)
                .pt(px(4.0))
                .debug_selector({
                    let selector = format!("directive-card-group-{}-{project}", group.slug());
                    move || selector
                }),
        );
        for diff_row in in_group {
            body = body.child(render_row(list, &project, diff_row, &views, now_ms, editing.as_ref(), theme, cx));
        }
    }
    for (ix, (pair, note, error)) in conflicts.iter().enumerate() {
        let (pick_project, hide_project) = (project.clone(), project.clone());
        body = body.child(rows::conflict_block(
            pair,
            ix,
            &format!("directive-card-conflict-{project}"),
            note.clone(),
            error.clone(),
            theme,
            cx,
            move |this: &mut RequiredActionsList, pair, side, cx| this.card_choose(&pick_project, pair, side, cx),
            move |this: &mut RequiredActionsList, pair, cx| this.card_hide_conflict(&hide_project, &pair, cx),
        ));
    }
    let accept_all_label = SharedString::from(format!("Accept all ({})", all_ids.len()));
    let accept_user_label = SharedString::from(if compact {
        "Accept David\u{2019}s only".to_owned()
    } else {
        format!("Accept David\u{2019}s only ({})", user_ids.len())
    });
    let footer = div()
        .flex()
        .flex_wrap()
        .items_center()
        .gap(px(6.0))
        .pt(px(4.0))
        .child(footer_button(
            format!("directive-card-accept-all-{project}"),
            accept_all_label,
            ButtonVariant::Primary,
            batch_busy || is_editing || all_ids.is_empty(),
            theme,
            {
                let project = project.clone();
                cx.listener(move |this, _: &gpui::ClickEvent, _, cx| this.card_accept(&project, false, cx))
            },
        ))
        .child(footer_button(
            format!("directive-card-accept-user-{project}"),
            accept_user_label,
            ButtonVariant::Secondary,
            batch_busy || is_editing || user_ids.is_empty(),
            theme,
            {
                let project = project.clone();
                cx.listener(move |this, _: &gpui::ClickEvent, _, cx| this.card_accept(&project, true, cx))
            },
        ))
        .child(footer_button(
            format!("directive-card-open-diff-{project}"),
            "Open diff",
            ButtonVariant::Ghost,
            false,
            theme,
            {
                let (space_id, item_id) = (row.space_id.clone(), row.work_item_id.clone());
                cx.listener(move |_, _: &gpui::ClickEvent, _, cx| {
                    cx.emit(RequiredActionsEvent::OpenDirectiveDiff {
                        space_id: space_id.clone(),
                        item_id: item_id.clone(),
                    })
                })
            },
        ))
        .child(div().flex_1())
        .child(footer_button(
            format!("directive-card-review-later-{project}"),
            "Review later",
            ButtonVariant::Ghost,
            false,
            theme,
            {
                let project = project.clone();
                cx.listener(move |this, _: &gpui::ClickEvent, _, cx| this.set_card_collapsed(&project, true, cx))
            },
        ));
    let actions = crate::components::needs_card_actions(capped, theme)
        .when_some(batch_error, |el, error| {
            el.child(rows::text(error, 11.0, theme.warning).debug_selector({
                let selector = format!("directive-card-error-{project}");
                move || selector
            }))
        })
        .child(footer);
    outer(row, theme).child(card.child(head).child(scroller.child(body)).child(actions)).into_any_element()
}

/// The list's own row container, so the card sorts and selects like any row.
fn outer(row: &RequiredActionRow, theme: &Theme) -> gpui::Stateful<gpui::Div> {
    crate::components::outline_required_action_row(
        SharedString::from(format!("required-actions-row-{}", row.request_id)),
        theme,
    )
    .border_l(px(3.0))
    .border_color(crate::status_style::needs_you_edge(row.kind, theme))
}

fn footer_button(
    selector: String,
    label: impl Into<SharedString>,
    variant: ButtonVariant,
    disabled: bool,
    theme: &Theme,
    on_click: impl Fn(&gpui::ClickEvent, &mut Window, &mut gpui::App) + 'static,
) -> gpui::Stateful<gpui::Div> {
    crate::components::button_disabled(SharedString::from(selector.clone()), label, variant, ButtonSize::Sm, theme, disabled)
        .debug_selector(move || selector)
        .when(!disabled, |el| el.on_click(on_click))
}

/// The one-line form on an item page: `Hand-off contents · N to review`, which
/// reveals the Directives section. No buttons. On a list that holds other
/// items' cards (a Space root, a parent project) it names the project and
/// opens that item instead.
fn compact(
    list: &RequiredActionsList,
    row: &RequiredActionRow,
    theme: &Theme,
    cx: &mut Context<RequiredActionsList>,
) -> AnyElement {
    let elsewhere = match &list.scope {
        RequestScope::Space(_) => true,
        RequestScope::Subtree { item_id, .. } => item_id != &row.work_item_id,
        RequestScope::Global => false,
    };
    let contents = match model::card_pending_count(&row.facts) {
        Some(count) => format!("Hand-off contents \u{00b7} {count} to review"),
        None => "Hand-off contents".to_owned(),
    };
    let label = if elsewhere {
        let project = row.path.rsplit(" \u{203a} ").next().unwrap_or(&row.path);
        format!("{project} \u{00b7} {contents}")
    } else {
        contents
    };
    let selector = format!("directive-card-line-{}", row.work_item_id);
    let (space_id, item_id) = (row.space_id.clone(), row.work_item_id.clone());
    outer(row, theme)
        .child(
            div()
                .id(SharedString::from(selector.clone()))
                .debug_selector(move || selector)
                .cursor_pointer()
                .text_size(crate::typography::ui_rems(crate::typography::CAPTION_SIZE))
                .text_color(theme.text)
                .hover(|el| el.text_color(theme.accent))
                .child(SharedString::from(label))
                .on_click(cx.listener(move |_, _, _, cx| {
                    let (space_id, item_id) = (space_id.clone(), item_id.clone());
                    cx.emit(if elsewhere {
                        RequiredActionsEvent::OpenItem { space_id, item_id }
                    } else {
                        RequiredActionsEvent::OpenDirectives { space_id, item_id }
                    })
                })),
        )
        .into_any_element()
}

/// Whether a new card starts open: only the previews ask for that.
#[cfg(feature = "snapshot")]
fn cards_open_on_first_draw(list: &RequiredActionsList) -> bool {
    list.directive_cards_open
}

#[cfg(not(feature = "snapshot"))]
fn cards_open_on_first_draw(_: &RequiredActionsList) -> bool {
    false
}

/// Open this list's lease on the project's shared store, once.
fn ensure(list: &mut RequiredActionsList, row: &RequiredActionRow, cx: &mut Context<RequiredActionsList>) {
    if list.directive_cards.contains_key(&row.work_item_id) {
        return;
    }
    let store = store_for(&list.state, &row.space_id, Some(row.work_item_id.as_str()), cx);
    let observation = cx.observe(&store, |_, _, cx| cx.notify());
    let finished = cx.subscribe(
        &store,
        |this: &mut RequiredActionsList, store: Entity<DirectivesStore>, event: &DirectivesEvent, cx| {
            this.directive_card_finished(store.entity_id(), event, cx)
        },
    );
    let lease = store.update(cx, |store, cx| store.open_surface(true, cx));
    list.directive_cards.insert(
        row.work_item_id.clone(),
        CardState {
            store,
            lease,
            collapsed: !cards_open_on_first_draw(list),
            edit: None,
            scroll: gpui::ScrollHandle::new(),
            _subscriptions: vec![observation, finished],
        },
    );
}

#[allow(clippy::too_many_arguments)]
fn render_row(
    list: &RequiredActionsList,
    project: &str,
    row: &DiffRow,
    views: &[mast_proto::directives::DirectiveView],
    now_ms: i64,
    editing: Option<&(String, Entity<ComposerInput>, Option<String>)>,
    theme: &Theme,
    cx: &mut Context<RequiredActionsList>,
) -> AnyElement {
    let chats = list.chats.clone();
    let chat_title = move |id: &str| chats.iter().find(|chat| chat.id == id).map(|chat| chat.title.clone());
    let store = list.directive_cards.get(project).map(|card| card.store.clone());
    let (busy, error) = match &store {
        Some(store) => {
            let store = store.read(cx);
            (store.is_busy(&row.id), store.error(&row.id).map(str::to_owned))
        }
        None => (false, None),
    };
    let row_base = format!("directive-card-row-{project}-{}", row.label);
    let id_cell = rows::text(row.label.clone(), 10.5, theme.text_muted)
        .font_family(theme.font_mono.clone())
        .flex_none()
        .w(px(44.0));
    let Some(view) = &row.view else {
        return div()
            .debug_selector(move || row_base)
            .flex()
            .gap(px(8.0))
            .child(id_cell)
            .child(rows::text(row.text.clone(), 12.0, theme.text))
            .into_any_element();
    };
    let meta = rows::row_meta(view, now_ms, &chat_title);
    let actions = model::row_actions(view, views);
    let is_editing = editing.is_some_and(|(id, _, _)| id == &row.id);
    let body: AnyElement = match editing.filter(|(id, _, _)| id == &row.id) {
        Some((_, input, problem)) => {
            let (save_project, cancel_project) = (project.to_owned(), project.to_owned());
            rows::edit_field(
                &row_base,
                input,
                problem.clone(),
                theme,
                cx,
                move |this: &mut RequiredActionsList, cx| this.save_card_edit(&save_project, cx),
                move |this: &mut RequiredActionsList, cx| this.cancel_card_edit(&cancel_project, cx),
            )
            .into_any_element()
        }
        None => rows::row_body(row, &meta, &row_base, theme).into_any_element(),
    };
    let buttons = (!is_editing).then(|| {
        let (project, row_id, row_text) = (project.to_owned(), row.id.clone(), view.text.clone());
        rows::row_buttons(
            &row_base,
            &actions,
            busy,
            theme,
            cx,
            move |this: &mut RequiredActionsList, action, targets, window, cx| {
                this.card_row_action(&project, &row_id, action, targets, &row_text, window, cx)
            },
        )
    });
    let error_selector = format!("{row_base}-error");
    div()
        .debug_selector(move || row_base)
        .flex()
        .flex_col()
        .gap(px(2.0))
        .py(px(3.0))
        .child(
            div()
                .flex()
                .items_start()
                .gap(px(8.0))
                .child(id_cell)
                .child(body)
                .children(buttons),
        )
        .when_some(error, |el, error| {
            el.child(
                rows::text(error, 11.0, theme.warning)
                    .pl(px(52.0))
                    .debug_selector(move || error_selector),
            )
        })
        .into_any_element()
}

impl RequiredActionsList {
    /// Drop the card state (and its lease on the store) of every project whose
    /// directive card is no longer an open request here.
    pub(super) fn prune_directive_cards(&mut self, open: &[RequiredActionRow]) {
        self.directive_cards.retain(|project, _| {
            open.iter().any(|row| {
                row.directive_review && row.resolution.is_none() && &row.work_item_id == project
            })
        });
    }

    #[cfg(test)]
    pub(super) fn has_directive_card(&self, project: &str) -> bool {
        self.directive_cards.contains_key(project)
    }

    #[cfg(test)]
    pub(super) fn directive_card_scroll_y(&self, project: &str) -> Option<gpui::Pixels> {
        self.directive_cards.get(project).map(|card| card.scroll.offset().y)
    }

    /// Reload the cards' stores whenever the window is activated again.
    pub(super) fn watch_directive_focus(&self, window: &mut Window, cx: &mut Context<Self>) {
        let stores: Vec<Entity<DirectivesStore>> =
            self.directive_cards.values().map(|card| card.store.clone()).collect();
        for store in stores {
            store.update(cx, |store, cx| store.watch_window_focus(window, cx));
        }
    }

    fn card_handles(&self, project: &str) -> Option<(Entity<DirectivesStore>, crate::work_outline::directives_store::SurfaceId)> {
        self.directive_cards
            .get(project)
            .map(|card| (card.store.clone(), card.lease.id()))
    }

    /// An action of a card's store finished: an edit field closes only on the
    /// reply that accepted it.
    pub(super) fn directive_card_finished(
        &mut self,
        store_id: gpui::EntityId,
        event: &DirectivesEvent,
        cx: &mut Context<Self>,
    ) {
        let DirectivesEvent::Finished { key, ok, surface } = event;
        let Some(project) = self
            .directive_cards
            .iter()
            .find(|(_, card)| card.store.entity_id() == store_id && card.lease.id() == *surface)
            .map(|(project, _)| project.clone())
        else {
            return;
        };
        if *ok
            && let Some(card) = self.directive_cards.get_mut(&project)
            && card.edit.as_ref().is_some_and(|edit| &edit.id == key)
        {
            card.edit = None;
        }
        cx.notify();
    }

    /// Resolve a "Which holds?" pair: one review, or a note that the choice is
    /// made in Instructions.
    fn card_choose(&mut self, project: &str, pair: ConflictPair, side: Side, cx: &mut Context<Self>) {
        let Some((store, surface)) = self.card_handles(project) else { return };
        store.update(cx, |store, cx| store.choose_conflict(surface, &pair, side, cx));
    }

    /// Hide a "Which holds?" pair for the session.
    fn card_hide_conflict(&mut self, project: &str, pair: &ConflictPair, cx: &mut Context<Self>) {
        let Some((store, _)) = self.card_handles(project) else { return };
        store.update(cx, |store, cx| store.hide_conflict(pair, cx));
    }

    fn set_card_collapsed(&mut self, project: &str, collapsed: bool, cx: &mut Context<Self>) {
        if let Some(card) = self.directive_cards.get_mut(project) {
            // Reopened after Review later, the body starts at the top again.
            if card.collapsed && !collapsed {
                card.scroll = gpui::ScrollHandle::new();
            }
            card.collapsed = collapsed;
            card.edit = None;
        }
        cx.notify();
    }

    /// Accept all (`user_only`: Accept David's only): one review of exactly the
    /// pending rows the card shows. Disabled while an edit field is open.
    fn card_accept(&mut self, project: &str, user_only: bool, cx: &mut Context<Self>) {
        let Some(card) = self.directive_cards.get(project) else { return };
        if card.edit.is_some() {
            return;
        }
        let Some((store, surface)) = self.card_handles(project) else { return };
        let ids = {
            let store = store.read(cx);
            let diff = effective_diff(store, project);
            let shown = rows::diff_rows(&diff, store.views(), model::lapse_floor(store.approved_base(), store.now_ms()));
            rows::shown_pending(&shown, Some(project), user_only)
        };
        if ids.is_empty() {
            return;
        }
        store.update(cx, |store, cx| store.accept_ids(surface, ids, cx));
    }

    #[allow(clippy::too_many_arguments)]
    fn card_row_action(
        &mut self,
        project: &str,
        row_id: &str,
        action: RowAction,
        targets: Vec<String>,
        row_text: &str,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if action == RowAction::Edit {
            self.begin_card_edit(project, row_id, row_text, window, cx);
            return;
        }
        let Some((store, surface)) = self.card_handles(project) else { return };
        let decisions = model::decisions_for(action, &targets, None);
        let key = row_id.to_owned();
        store.update(cx, |store, cx| store.review_row(surface, key, decisions, cx));
    }

    fn begin_card_edit(&mut self, project: &str, id: &str, text: &str, window: &mut Window, cx: &mut Context<Self>) {
        if !self.directive_cards.contains_key(project) {
            return;
        }
        let input = rows::new_edit_input(text.to_owned(), cx);
        let key = project.to_owned();
        let submitted = cx.subscribe(&input, move |this: &mut Self, _, event, cx| {
            if matches!(event, ComposerInputEvent::Submitted) {
                this.save_card_edit(&key, cx);
            }
        });
        let handle = input.read(cx).focus_handle(cx);
        window.focus(&handle, cx);
        if let Some(card) = self.directive_cards.get_mut(project) {
            card.edit = Some(CardEdit {
                id: id.to_owned(),
                input,
                error: None,
                _submitted: submitted,
            });
        }
        cx.notify();
    }

    /// Cancel writes nothing.
    fn cancel_card_edit(&mut self, project: &str, cx: &mut Context<Self>) {
        if let Some(card) = self.directive_cards.get_mut(project) {
            card.edit = None;
        }
        cx.notify();
    }

    /// Save sends one `edit` decision (which also approves a pending row); the
    /// field closes when the reply says it applied.
    fn save_card_edit(&mut self, project: &str, cx: &mut Context<Self>) {
        let Some(card) = self.directive_cards.get_mut(project) else { return };
        let Some(edit) = &card.edit else { return };
        let id = edit.id.clone();
        let text = edit.input.read(cx).text().to_string().trim().to_owned();
        let problem = rows::edit_problem(&text);
        if let Some(edit) = &mut card.edit {
            edit.error = problem.clone();
        }
        if problem.is_some() {
            cx.notify();
            return;
        }
        let (store, surface) = (card.store.clone(), card.lease.id());
        let decisions = vec![model::edit_decision(&id, &text)];
        store.update(cx, |store, cx| store.review_row(surface, id, decisions, cx));
    }
}

#[cfg(test)]
#[path = "directive_card_tests.rs"]
mod tests;
