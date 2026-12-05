//! Hover actions on Overview rail rows (02-outline: "hover: open · pin ·
//! archive"). Minimal and Guided only (`secondary_surfaces`); Compact keeps
//! them in the context menu. The cluster sits after the row's body, which
//! truncates to make room; the D-68 stripe is untouched.

use super::*;

/// What a hovered row's actions act on.
pub(super) struct HoverTargets {
    /// The live work item the row stands for (Open page, Archive).
    pub item: Option<(String, String)>,
    /// The Chat the row opens (Open in the right pane, Pin, and Archive
    /// for a plain chat row).
    pub chat: Option<String>,
}

impl HoverTargets {
    pub(super) fn of(row: &OutlineRow) -> Self {
        let item = row
            .item()
            .filter(|item| !item.archived)
            .map(|item| (item.space_id.clone(), item.item_id.clone()));
        let chat = row
            .open_chat()
            .filter(|chat| !chat.dangling && !chat.chat.archived)
            .map(|chat| chat.chat.id.clone())
            .or_else(|| row.role().and_then(|role| role.chat_id.clone()))
            .or_else(|| {
                row.item()
                    .and_then(|item| item.combined_role.as_deref())
                    .and_then(|role| role.chat_id.clone())
            });
        Self { item, chat }
    }

    fn is_empty(&self) -> bool {
        self.item.is_none() && self.chat.is_none()
    }
}

impl OutlineView {
    pub(super) fn set_hovered_row(&mut self, key: &str, hovered: bool, cx: &mut Context<Self>) {
        let next = if hovered {
            Some(key.to_owned())
        } else if self.hovered_row.as_deref() == Some(key) {
            None
        } else {
            return;
        };
        if self.hovered_row != next {
            self.hovered_row = next;
            cx.notify();
        }
    }

    /// Previews: show the row `key` as hovered (`MAST_PREVIEW_HOVER_ROW`).
    #[cfg(feature = "snapshot")]
    pub(crate) fn show_snapshot_hovered_row(&mut self, key: String, cx: &mut Context<Self>) {
        self.hovered_row = Some(key);
        cx.notify();
    }

    /// ⌘-click on a chat row, or its Open hover action: the chat opens in
    /// the right pane (Minimal, Guided) or as the main window over the dock
    /// (Compact), beside the chat already open.
    pub(super) fn open_chat_in_pane(&self, chat_id: String, cx: &mut Context<Self>) {
        if let Some(shell) = self.shell.as_ref().and_then(WeakEntity::upgrade) {
            shell.update(cx, |shell, cx| {
                shell.open_chat_in_overview_pane(chat_id, cx)
            });
        }
    }

    /// The hovered sidebar row's actions, or `None` for any other row.
    pub(super) fn hover_actions(
        &self,
        row: &OutlineRow,
        key: &str,
        pinned: bool,
        renaming: bool,
        theme: &Theme,
        cx: &mut Context<Self>,
    ) -> Option<AnyElement> {
        if !self.sidebar
            || !theme.ui_style.behavior.secondary_surfaces
            || renaming
            || self.hovered_row.as_deref() != Some(key)
        {
            return None;
        }
        let targets = HoverTargets::of(row);
        if targets.is_empty() {
            return None;
        }
        let stop = |_: &gpui::MouseDownEvent, _: &mut Window, cx: &mut App| cx.stop_propagation();
        let mut actions = crate::components::outline_hover_actions(key, theme);
        // Open: an item row opens its page, a chat row the chat in the
        // right pane (⌘-click does the same from the row itself).
        let open = match (&targets.item, &targets.chat) {
            (Some((space_id, item_id)), _) => {
                let (space_id, item_id) = (space_id.clone(), item_id.clone());
                crate::components::outline_hover_action(
                    key,
                    "open",
                    crate::icons::DOCUMENT,
                    "Open page",
                    false,
                    theme,
                )
                .on_mouse_down(gpui::MouseButton::Left, stop)
                .on_click(cx.listener(move |this, _, _, cx| {
                    cx.stop_propagation();
                    this.open_item_details(space_id.clone(), item_id.clone(), cx);
                }))
            }
            (None, Some(chat_id)) => {
                let chat_id = chat_id.clone();
                crate::components::outline_hover_action(
                    key,
                    "open",
                    crate::icons::SPLIT_COLUMNS,
                    "Open in right pane",
                    false,
                    theme,
                )
                .on_mouse_down(gpui::MouseButton::Left, stop)
                .on_click(cx.listener(move |this, _, _, cx| {
                    cx.stop_propagation();
                    this.open_chat_in_pane(chat_id.clone(), cx);
                }))
            }
            (None, None) => unreachable!("empty targets return early"),
        };
        actions = actions.child(open);
        if let Some(chat_id) = targets.chat.clone() {
            actions = actions.child(
                crate::components::outline_hover_action(
                    key,
                    "pin",
                    crate::icons::PIN,
                    if pinned { "Unpin" } else { "Pin" },
                    pinned,
                    theme,
                )
                .on_mouse_down(gpui::MouseButton::Left, stop)
                .on_click(cx.listener(move |this, _, _, cx| {
                    cx.stop_propagation();
                    if let Some(shell) = this.shell.as_ref().and_then(WeakEntity::upgrade) {
                        let chat_id = chat_id.clone();
                        shell.update(cx, |shell, cx| shell.set_chat_pinned(chat_id, !pinned, cx));
                    }
                })),
            );
        }
        // Archive: a work item opens its Archive dialog; a plain chat row
        // archives the chat. A role row's chat is archived from its menu.
        let archive_item = targets.item.clone();
        let archive_chat = row
            .chat()
            .filter(|chat| !chat.dangling && !chat.chat.archived)
            .map(|chat| chat.chat.id.clone());
        if archive_item.is_some() || archive_chat.is_some() {
            actions = actions.child(
                crate::components::outline_hover_action(
                    key,
                    "archive",
                    crate::icons::ARCHIVE_MINIMALISTIC,
                    "Archive",
                    false,
                    theme,
                )
                .on_mouse_down(gpui::MouseButton::Left, stop)
                .on_click(cx.listener(move |this, _, window, cx| {
                    cx.stop_propagation();
                    let Some(shell) = this.shell.as_ref().and_then(WeakEntity::upgrade) else {
                        return;
                    };
                    let (item, chat) = (archive_item.clone(), archive_chat.clone());
                    shell.update(cx, |shell, cx| match (item, chat) {
                        (Some((space_id, item_id)), _) => {
                            shell.archive_work_item(space_id, item_id, window, cx)
                        }
                        (None, Some(chat_id)) => shell.archive_chat(chat_id, cx),
                        (None, None) => {}
                    });
                })),
            );
        }
        Some(actions.into_any_element())
    }
}
