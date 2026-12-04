use super::*;

pub(super) struct PendingSelectionPress {
    position: Point<Pixels>,
    /// Stable message-qualified text key, shared by live and settled rows.
    key: Arc<str>,
    offset: usize,
}

impl Transcript {
    pub(super) fn selection_holds_viewport(&self) -> bool {
        self.selection_press.is_some() || self.selection_drag_position.is_some()
    }

    pub(super) fn on_selection_mouse_move(
        &mut self,
        event: &MouseMoveEvent,
        _window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if event.pressed_button != Some(MouseButton::Left) || cx.has_active_drag() {
            self.finish_selection_gesture(cx);
            return;
        }
        if let Some(press) = self.selection_press.take() {
            let travel = event.position - press.position;
            if f32::from(travel.x).hypot(f32::from(travel.y)) < SELECTION_PRESS_SLOP_PX {
                self.selection_press = Some(press);
                return;
            }
            crate::markdown::selection::begin(&press.key, press.offset);
            self.cancel_user_hold();
            self.hold_viewport_for_selection(event.position);
        }
        if self.selection_drag_position.is_none() {
            return;
        }
        if !crate::markdown::selection::is_dragging() {
            self.finish_selection_gesture(cx);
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
                self.pause_selection_follow();
            }
            return;
        }
        self.selection_press = None;
        self.hold_viewport_for_selection(event.position);
        cx.notify();
    }

    fn hold_viewport_for_selection(&mut self, position: Point<Pixels>) {
        self.selection_drag_position = Some(position);
        self.discard_pending_viewport();
        self.user_collapse_scroll = None;
        self.pause_selection_follow();
    }

    fn pause_selection_follow(&mut self) {
        self.scroll_anim = None;
        self.spring_last_tick = None;
        self.own_turn_last_tick = None;
        self.materialize_scroll_anchor();
    }

    /// End a press or drag whose mouse-up will not arrive (window focus
    /// loss). Keeps the selected text and resumes following like a release.
    pub(super) fn cancel_selection_gesture(&mut self, cx: &mut Context<Self>) {
        self.finish_selection_gesture(cx);
    }

    pub(super) fn finish_selection_gesture(&mut self, cx: &mut Context<Self>) {
        let was_selecting = self.selection_drag_position.is_some();
        if self.selection_press.take().is_none() && !was_selecting {
            return;
        }
        self.stop_selection_scroll();
        if was_selecting && let Some(_text) = crate::markdown::selection::end_active_drag() {
            // X11 middle-click paste parity, including the case where the
            // anchor row has virtualized away and cannot receive mouse-up.
            #[cfg(any(target_os = "linux", target_os = "freebsd"))]
            cx.write_to_primary(ClipboardItem::new_string(_text));
        }
        self.last_scroll_distance = self.distance_from_bottom();
        self.show_jump_button = !self.pinned
            && !self.own_turn.as_ref().is_some_and(|turn| turn.held)
            && jump_visibility(self.show_jump_button, self.last_scroll_distance);
        if self.pinned {
            if motion::reduced_motion(cx) {
                self.list.scroll_to_end();
                self.last_scroll_distance = 0.0;
            } else {
                self.wake_spring();
            }
        }
        cx.notify();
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
            self.finish_selection_gesture(cx);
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
        if step < 0.0 {
            // Scrolling up into history is navigation: drop the tail pin so
            // release keeps the selection in view instead of resuming.
            self.begin_scroll_navigation();
        }
        self.list.scroll_by(px(step));
        self.last_scroll_distance = self.distance_from_bottom();
        self.show_jump_button = jump_visibility(self.show_jump_button, self.last_scroll_distance);
        cx.notify();
        self.schedule_selection_scroll(cx);
    }
}
