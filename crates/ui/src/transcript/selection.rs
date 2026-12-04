use super::*;

pub(super) struct PendingSelectionPress {
    position: Point<Pixels>,
    key: Arc<str>,
    offset: usize,
}

impl Transcript {
    pub(super) fn on_selection_mouse_move(
        &mut self,
        event: &MouseMoveEvent,
        _window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if let Some(press) = self.selection_press.take()
            && !self.promote_selection_press(press, event, cx)
        {
            return;
        }
        if !event.dragging() || !crate::markdown::selection::is_dragging() {
            self.stop_selection_scroll();
            return;
        }
        self.selection_drag_position = Some(event.position);
        if render::update_drag_at(event.position) {
            cx.notify();
        }
        self.schedule_selection_scroll(cx);
    }

    pub(super) fn on_selection_mouse_down(
        &mut self,
        event: &gpui::MouseDownEvent,
        _window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        // Text listeners claim the drag before it bubbles here. Stop following
        // immediately: a stream commit can otherwise virtualize the anchor
        // before the first mouse move.
        if !crate::markdown::selection::is_dragging() {
            self.selection_press = render::drag_anchor_near(event.position).map(|(key, offset)| {
                PendingSelectionPress {
                    position: event.position,
                    key,
                    offset,
                }
            });
            if self.selection_press.is_some() {
                // Keep the pressed row in view while waiting for pointer travel.
                // Keep the follow intent so a click can resume it on release.
                self.materialize_scroll_anchor();
            }
            return;
        }
        self.selection_press = None;
        self.selection_drag_position = Some(event.position);
        self.release_viewport_for_selection();
        cx.notify();
    }

    /// Handle a move while a text-less press is pending. True once it has
    /// become a selection drag, false while it is still a click or was
    /// abandoned (button released, or another control started its own drag).
    fn promote_selection_press(
        &mut self,
        press: PendingSelectionPress,
        event: &MouseMoveEvent,
        cx: &mut Context<Self>,
    ) -> bool {
        if !event.dragging() || cx.has_active_drag() {
            self.resume_following_after_selection_press(cx);
            return false;
        }
        let travel = event.position - press.position;
        if f32::from(travel.x).hypot(f32::from(travel.y)) < SELECTION_PRESS_SLOP_PX {
            self.selection_press = Some(press);
            return false;
        }
        crate::markdown::selection::begin(&press.key, press.offset);
        self.cancel_user_hold();
        self.release_viewport_for_selection();
        true
    }

    pub(super) fn cancel_selection_press(&mut self, cx: &mut Context<Self>) {
        if self.selection_press.take().is_some() {
            self.resume_following_after_selection_press(cx);
        }
    }

    fn resume_following_after_selection_press(&mut self, cx: &mut Context<Self>) {
        if self.pinned && motion::reduced_motion(cx) {
            self.list.scroll_to_end();
        }
        cx.notify();
    }

    fn release_viewport_for_selection(&mut self) {
        self.discard_pending_viewport();
        self.user_collapse_scroll = None;
        self.stop_automatic_scrolling();
        self.materialize_scroll_anchor();
    }

    pub(super) fn on_selection_mouse_up(
        &mut self,
        _event: &MouseUpEvent,
        _window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let was_selecting = self.selection_drag_position.is_some();
        self.cancel_selection_press(cx);
        self.stop_selection_scroll();
        if let Some(_text) = crate::markdown::selection::end_active_drag() {
            // X11 middle-click paste parity, including the case where the
            // anchor row has virtualized away and cannot receive mouse-up.
            #[cfg(any(target_os = "linux", target_os = "freebsd"))]
            cx.write_to_primary(ClipboardItem::new_string(_text));
        }
        if was_selecting {
            self.last_scroll_distance = self.distance_from_bottom();
            self.show_jump_button =
                jump_visibility(self.show_jump_button, self.last_scroll_distance);
            cx.notify();
        }
    }

    pub(super) fn stop_selection_scroll(&mut self) {
        self.selection_drag_position = None;
        self.selection_scroll_task = None;
    }

    pub(super) fn schedule_selection_scroll(&mut self, cx: &mut Context<Self>) {
        if self.selection_scroll_task.is_some() || !crate::markdown::selection::is_dragging() {
            return;
        }
        let Some(position) = self.selection_drag_position else {
            return;
        };
        if selection_scroll_step(self.list.viewport_bounds(), position) == 0.0 {
            return;
        }
        self.selection_scroll_task = Some(cx.spawn(async move |this, cx| {
            cx.background_executor()
                .timer(Duration::from_millis(SELECTION_SCROLL_TICK_MS))
                .await;
            let _ = this.update(cx, |transcript, cx| {
                transcript.selection_scroll_task = None;
                transcript.step_selection_scroll(cx);
            });
        }));
    }

    pub(super) fn step_selection_scroll(&mut self, cx: &mut Context<Self>) {
        if !crate::markdown::selection::is_dragging() {
            self.stop_selection_scroll();
            return;
        }
        let Some(position) = self.selection_drag_position else {
            return;
        };
        let step = selection_scroll_step(self.list.viewport_bounds(), position);
        if step == 0.0 {
            return;
        }

        // Resolve against the registry painted after the previous step before
        // moving it again. This is what lets a stationary edge pointer consume
        // successive virtualized rows.
        render::update_drag_at(position);
        self.begin_scroll_navigation();
        self.list.scroll_by(px(step));
        self.last_scroll_distance = self.distance_from_bottom();
        self.show_jump_button = jump_visibility(self.show_jump_button, self.last_scroll_distance);
        cx.notify();
        self.schedule_selection_scroll(cx);
    }

}
