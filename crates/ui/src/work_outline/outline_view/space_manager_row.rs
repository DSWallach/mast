//! The Space Manager on its Space's row (Space Manager option C): the role's
//! rail, a "Space Manager \u{b7} <state>" sub-line and an SM chip. Clicking it
//! opens the role's chat, or starts the chat when the row is a placeholder.
//! A single-Space outline has no Space row, so it shows the same entry above
//! the Space-root instructions entry. With roles not combined with their
//! item, the Space Manager is instead its own row, first under its Space.

use gpui::{AnyElement, Context, IntoElement, SharedString, div, prelude::*, px};
use mast_theme::RoleColorKey;

use super::super::model::SpaceManagerRow;
use super::{OutlineEvent, OutlineView};
use crate::theme::Theme;

/// The sub-line's text.
pub(super) fn sub_line(row: &SpaceManagerRow) -> String {
    format!("Space Manager \u{b7} {}", row.state_label())
}

/// The "SM" chip: a shield and the role's short name in its colour.
pub(super) fn chip(id: &str, theme: &Theme) -> AnyElement {
    let colour = theme.role_strip(RoleColorKey::SpaceManager);
    let text = theme.identity_foreground(colour);
    let id = id.to_owned();
    div()
        .id(SharedString::from(id.clone()))
        .debug_selector(move || id.clone())
        .flex_none()
        .flex()
        .items_center()
        .gap(px(3.0))
        .px(px(5.0))
        .rounded(px(theme.ui_style.radius_roles().chip.unwrap_or(4.0)))
        .border_1()
        .border_color(colour)
        .text_size(crate::typography::ui_rems(crate::typography::CAPTION_SIZE))
        .font_weight(gpui::FontWeight::BOLD)
        .text_color(text)
        .child(crate::icons::icon(crate::icons::SHIELD).size(px(10.0)).text_color(text))
        .child("SM")
        .into_any_element()
}

impl OutlineView {
    /// Open the Space Manager's chat; a placeholder starts it first.
    pub(super) fn open_space_manager(&mut self, row: &SpaceManagerRow, cx: &mut Context<Self>) {
        if let Some(chat_id) = &row.chat_id {
            cx.emit(OutlineEvent::OpenChat(chat_id.clone()));
            return;
        }
        // One start per Space at a time; a second click waits for the first.
        if !self.space_manager_starting.insert(row.space_id.clone()) {
            return;
        }
        let space_id = row.space_id.clone();
        let task = self.state.read(cx).work_outline_actions().start_space_manager(
            mast_proto::StartSpaceManagerParams {
                space_id: space_id.clone(),
                prompt: None,
                config: None,
                operation_id: super::new_operation_id(),
                target_device_id: None,
            },
        );
        cx.notify();
        cx.spawn(async move |this, cx| {
            let result = task.await;
            this.update(cx, |this, cx| {
                this.space_manager_starting.remove(&space_id);
                match result {
                    Ok(reply) => cx.emit(OutlineEvent::OpenChat(reply.chat_id)),
                    Err(error) => {
                        this.show_error(format!("The Space Manager didn't start: {error}"), cx)
                    }
                }
                cx.notify();
            })
            .ok();
        })
        .detach();
    }

    /// Whether a start of `space_id`'s Space Manager is in flight (the row
    /// reads "starting").
    #[cfg(test)]
    pub(crate) fn space_manager_is_starting(&self, space_id: &str) -> bool {
        self.space_manager_starting.contains(space_id)
    }

    fn space_manager_state(&self, row: &SpaceManagerRow) -> String {
        if self.space_manager_starting.contains(&row.space_id) {
            "Space Manager \u{b7} starting".to_owned()
        } else {
            sub_line(row)
        }
    }

    /// Whether the single-Space entry is the open selection: its chat is in
    /// the chat panel, or Details shows its row. A single-Space outline has
    /// no Space row to highlight, so the entry carries the highlight.
    pub(crate) fn space_manager_entry_selected(&self, row: &SpaceManagerRow) -> bool {
        row.chat_id
            .as_deref()
            .is_some_and(|id| self.panel_chat.as_deref() == Some(id))
            || self.details_key.as_deref()
                == Some(super::super::model::row_key::space_manager(&row.space_id).as_str())
    }

    /// The single-Space entry: the Space's name over the sub-line, the rail
    /// and the chip.
    pub(super) fn render_space_manager_entry(
        &self,
        row: &SpaceManagerRow,
        label: &str,
        theme: &Theme,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let colour = theme.role_strip(RoleColorKey::SpaceManager);
        let open = row.clone();
        let selected = self.space_manager_entry_selected(row);
        div()
            .id("outline-space-manager-row")
            .debug_selector(|| "outline-space-manager-row".into())
            // A marker a flow can find: the entry is the open selection.
            .when(selected, |el| {
                el.child(
                    div()
                        .absolute()
                        .size_0()
                        .debug_selector(|| "outline-space-manager-row-selected".into()),
                )
            })
            .role(gpui::Role::Button)
            .aria_label(SharedString::from(format!("{label}, {}", sub_line(row))))
            .relative()
            .flex_none()
            .mx(px(8.0))
            .mb(px(4.0))
            .pl(px(12.0))
            .pr(px(6.0))
            .py(px(4.0))
            .flex()
            .items_center()
            .gap(px(6.0))
            .cursor_pointer()
            .rounded(px(theme.ui_style.tokens.panel_radius.unwrap_or(4.0)))
            .border_1()
            .border_color(gpui::transparent_black())
            .when(selected, |el| {
                el.bg(theme.element_hover)
                    .border_color(theme.accent.opacity(0.6))
            })
            .hover(|el| el.bg(theme.element_hover))
            // D-68: a placeholder (no live holder) carries no stripe.
            .children(
                row.is_live()
                    .then(|| crate::components::role_accent_strip(colour, theme))
                    .flatten()
                    .map(|strip| strip.debug_selector(|| "outline-rail-space-manager".into())),
            )
            .child(
                crate::icons::icon(crate::icons::FOLDER)
                    .size(px(14.0))
                    .text_color(theme.text_muted),
            )
            .child(
                div()
                    .flex_1()
                    .min_w_0()
                    .flex()
                    .flex_col()
                    .child(
                        div()
                            .truncate()
                            .font_weight(gpui::FontWeight::SEMIBOLD)
                            .text_color(theme.text)
                            .child(SharedString::from(label.to_owned())),
                    )
                    .child(
                        div()
                            .id("outline-space-manager-state")
                            .role(gpui::Role::Group)
                            .aria_label(SharedString::from(self.space_manager_state(row)))
                            .debug_selector(|| "outline-space-manager-state".into())
                            .truncate()
                            .text_size(crate::typography::ui_rems(crate::typography::CAPTION_SIZE))
                            .text_color(theme.text_muted)
                            .child(SharedString::from(self.space_manager_state(row))),
                    ),
            )
            .child(chip("outline-space-manager-chip", theme))
            .on_click(cx.listener(move |this, _, _, cx| {
                if !this.is_editing() {
                    this.open_space_manager(&open, cx);
                }
            }))
            .into_any_element()
    }

    /// The multi-Space row's part: the sub-line and chip after the Space's
    /// name, one click target that opens the Space Manager.
    pub(super) fn render_space_manager_inline(
        &self,
        row: &SpaceManagerRow,
        theme: &Theme,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let id = format!("outline-space-manager-{}", row.space_id);
        let selector = id.clone();
        let open = row.clone();
        div()
            .id(SharedString::from(id.clone()))
            .debug_selector(move || selector.clone())
            .role(gpui::Role::Button)
            .aria_label(SharedString::from(sub_line(row)))
            .flex_none()
            .flex()
            .items_center()
            .gap(px(4.0))
            .cursor_pointer()
            .child({
                let state = format!("{id}-state");
                div()
                    .id(SharedString::from(state.clone()))
                    .debug_selector(move || state.clone())
                    .role(gpui::Role::Group)
                    .aria_label(SharedString::from(self.space_manager_state(row)))
                    .text_size(crate::typography::ui_rems(crate::typography::CAPTION_SIZE))
                    .text_color(theme.text_muted)
                    .child(SharedString::from(self.space_manager_state(row)))
            })
            .child(chip(&format!("{id}-chip"), theme))
            .on_click(cx.listener(move |this, _, _, cx| {
                cx.stop_propagation();
                if !this.is_editing() {
                    this.open_space_manager(&open, cx);
                }
            }))
            .into_any_element()
    }

    /// The body of the Space Manager's own row (roles not combined): the
    /// holder's title, then the sub-line and chip. The row's click opens the
    /// chat, or starts it from the placeholder.
    pub(super) fn render_space_manager_row_body(
        &self,
        row: &SpaceManagerRow,
        theme: &Theme,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        div()
            .flex_1()
            .min_w_0()
            .flex()
            .items_center()
            .gap(px(6.0))
            .child(
                div()
                    .flex_1()
                    .min_w_0()
                    .truncate()
                    .text_color(theme.text)
                    .child(SharedString::from(row.label().to_owned())),
            )
            .child(self.render_space_manager_inline(row, theme, cx))
            .into_any_element()
    }
}
