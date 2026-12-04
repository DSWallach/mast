//! One live headless app: the real shell on `HeadlessAppContext`, the real
//! in-process engine booted behind it on the scratch data dir, and input
//! through the public `Window::dispatch_event` / `dispatch_keystroke`.
//!
//! Locator -> bounds -> input -> settle -> tree. No window, no renderer unless
//! a PNG was asked for at start.

use std::path::Path;
use std::sync::Arc;
use std::time::{Duration, Instant};

use gpui::{
    AnyWindowHandle, Entity, HeadlessAppContext, Keystroke, Modifiers, MouseButton,
    MouseDownEvent, MouseMoveEvent, MouseUpEvent, PlatformInput, ScrollDelta, ScrollWheelEvent,
    TouchPhase, point, px, size,
};
use mast_ui::{
    shell::Shell,
    appearance::AppearanceMode,
    ui_style::{UiLayout, UiStyleId},
};

use crate::tree::{Frame, Rect};

pub const VIEWPORT: (f32, f32) = (1200.0, 800.0);
/// Draws per settle, so a never-quiet UI cannot hang a step. Sized for the
/// own-send glide, which eases the prompt up over several dozen frames.
const MAX_DRAWS: u32 = 90;
/// Real time given to each frame that ran `on_next_frame` callbacks; the
/// scroll glide and spring ease by elapsed wall time.
const FRAME_SLEEP: Duration = Duration::from_millis(16);
/// Frame-callback draws with an unchanged tree before the step ends. A glide
/// changes the tree as soon as rows scroll into view; a spinner never does, so
/// this stops it costing the full cap on every step.
const ANIMATION_QUIET_DRAWS: u32 = 20;
/// Time given to engine replies (tokio threads) to land before a step ends.
const QUIET_CHECKS: u32 = 3;
const QUIET_SLEEP: Duration = Duration::from_millis(30);

#[derive(Debug, Clone, Default, PartialEq)]
pub struct Timing {
    /// Wall time of the whole step, input included.
    pub wall_ms: f64,
    /// Summed wall time of `Window::draw` over the step.
    pub draw_ms: f64,
    pub draws: u32,
    /// Of `draws`, how many ran a next-frame callback (glide, spring, spinner).
    pub animated: u32,
    pub nodes: usize,
    /// Not counted: gpui exposes no cheap notify counter.
    pub notifies: Option<u64>,
}

#[cfg(test)]
pub(crate) struct CancelShutdownWait {
    pub cancel_first: tokio::sync::oneshot::Receiver<()>,
    pub second_started: tokio::sync::oneshot::Sender<()>,
}

#[cfg(test)]
type ShutdownProgress = Arc<dyn Fn(&'static str) + Send + Sync>;

pub struct Session {
    // Field order matters: the shell handle must drop before the context, or
    // gpui reports it as a leaked handle.
    shell: Entity<Shell>,
    cx: HeadlessAppContext,
    window: AnyWindowHandle,
    render: bool,
    frame: Frame,
    header: String,
    driver_artifact_renderer_installed: bool,
    // Drives the UI tasks and restart coordination.
    _runtime: Arc<tokio::runtime::Runtime>,
    #[cfg(test)]
    pub(crate) drain_pending: Option<tokio::sync::oneshot::Sender<()>>,
    #[cfg(test)]
    pub(crate) cancel_shutdown_wait: Option<CancelShutdownWait>,
    #[cfg(test)]
    pub(crate) pin_drain_timeout: Duration,
    #[cfg(test)]
    pub(crate) advance_pin_ack_clock: Option<Duration>,
    #[cfg(test)]
    pub(crate) shutdown_progress: Option<ShutdownProgress>,
}

fn init_app(
    cx: &mut gpui::App,
    data: &Path,
    runtime: &tokio::runtime::Handle,
    flow: bool,
) {
    gpui_tokio::init_from_handle(cx, runtime.clone());
    gpui_base::init(cx);
    // Settle: animations jump to their end state.
    cx.set_reduce_motion(true);
    let mut s = mast_ui::settings::UiSettings::default();
    if flow {
        s.appearance = AppearanceMode::Light;
    } else {
        s.ui_style = UiStyleId::Default;
        s.ui_layout = UiLayout::Minimal;
        s.appearance = AppearanceMode::Dark;
        s.sidebar_collapsed = false;
    }
    s.live_app_icon = false;
    s.show_menu_bar_item = false;
    mast_ui::settings::init(s.clone(), data, cx);
    mast_ui::ui_style::init_with_layout(s.ui_style, s.ui_layout, cx);
    let fonts = mast_ui::typography::register_fonts(cx);
    mast_ui::typography::init(
        s.ui_font_family.clone(),
        s.ui_font_size,
        s.terminal_font_family.clone(),
        s.terminal_font_size,
        s.code_font_family.clone(),
        s.code_font_size,
        fonts,
        cx,
    );
    mast_ui::history::init(
        s.git_history_columns,
        s.git_history_column_widths,
        s.git_history_column_order,
        s.git_history_author_display,
        cx,
    );
    mast_ui::composer::init(cx, s.composer_send_behavior);
    mast_ui::terminal::panel::init(cx);
    mast_ui::app_menus::bind_keys(cx);
    mast_ui::theme_library::init(data, cx);
    mast_ui::appearance::init(
        s.appearance,
        s.theme_selection,
        s.accent,
        s.surface,
        cx,
    );
}

fn rect_of(bounds: &gpui::Bounds<gpui::Pixels>) -> Rect {
    [
        f32::from(bounds.origin.x),
        f32::from(bounds.origin.y),
        f32::from(bounds.size.width),
        f32::from(bounds.size.height),
    ]
}

impl Session {
    /// Open the window on `rows`, draw once, then boot the engine behind it.
    /// Booting before the window exists panics ("Leases must be ended"): the
    /// attach notification reaches the shell's observer mid-`open_window`.
    pub fn open(
        data: &Path,
        header_prefix: String,
        rows: mast_ui::snapshot::WorldRows,
        runtime: Arc<tokio::runtime::Runtime>,
        render: bool,
        flow: bool,
        restartable: bool,
    ) -> Result<Self, String> {
        let handle = runtime.handle().clone();
        let _guard = handle.enter();
        let native = gpui_platform::current_platform(true);
        let renderer: fn() -> Option<Box<dyn gpui::PlatformHeadlessRenderer>> = if render {
            gpui_platform::current_headless_renderer
        } else {
            || None
        };
        let mut cx = HeadlessAppContext::with_platform(
            native.text_system(),
            Arc::new(mast_ui::icons::Assets),
            renderer,
        );
        cx.set_a11y_enabled(true);
        cx.update(|cx| init_app(cx, data, &handle, flow));
        let dir = data.to_path_buf();
        let shell = std::rc::Rc::new(std::cell::RefCell::new(None));
        let slot = shell.clone();
        let window = cx
            .open_window(size(px(VIEWPORT.0), px(VIEWPORT.1)), move |_, cx| {
                let entity = mast_ui::snapshot::world_shell(dir, rows, cx);
                *slot.borrow_mut() = Some(entity.clone());
                entity
            })
            .map_err(|e| format!("open window: {e:#}"))?;
        let shell = shell.borrow_mut().take().ok_or("shell was not created")?;
        cx.update_window(window.into(), |_, w, _| w.set_window_title("Mast"))
            .map_err(|e| e.to_string())?;
        let mut session = Self {
            cx,
            window: window.into(),
            shell,
            render,
            frame: Frame::default(),
            header: header_prefix,
            driver_artifact_renderer_installed: false,
            _runtime: runtime,
            #[cfg(test)]
            drain_pending: None,
            #[cfg(test)]
            cancel_shutdown_wait: None,
            #[cfg(test)]
            pin_drain_timeout: Duration::from_secs(20),
            #[cfg(test)]
            advance_pin_ack_clock: None,
            #[cfg(test)]
            shutdown_progress: None,
        };
        session.draw();
        session.draw();
        let shell = session.shell.clone();
        session.cx.update(|cx| {
            if restartable {
                mast_ui::snapshot::world_boot_restartable_engine(&shell, cx);
            } else {
                mast_ui::snapshot::world_boot_engine(&shell, cx);
            }
        });
        session.wait_for_engine(Duration::from_secs(20), restartable)?;
        Ok(session)
    }

    /// Pump the UI until pin writes are acknowledged, then wait on the engine.
    pub fn shutdown_engine(&mut self) -> Result<(), String> {
        #[cfg(test)]
        let shutdown_progress = self.shutdown_progress.clone();
        let progress = move |phase: &'static str| {
            #[cfg(test)]
            if let Some(report) = &shutdown_progress {
                report(phase);
            }
            #[cfg(not(test))]
            let _ = phase;
        };
        progress("freezing fixture pin submission");
        let restart = self
            .cx
            .update(|cx| mast_ui::snapshot::world_begin_restart(&self.shell, cx))?;
        progress("draining sidebar pin acknowledgements");
        if let Err(error) = self.drain_pin_writes(&restart) {
            self.cx
                .update(|cx| mast_ui::snapshot::world_cancel_restart(&self.shell, cx));
            return Err(error);
        }
        progress("pin acknowledgements drained; dispatching owned shutdown");
        #[cfg(test)]
        let cancel_wait = self.cancel_shutdown_wait.take();
        let task = self._runtime.spawn(async move {
            #[cfg(test)]
            if let Some(cancel) = cancel_wait {
                let first = tokio::spawn(restart.clone().shutdown());
                cancel
                    .cancel_first
                    .await
                    .map_err(|error| error.to_string())?;
                first.abort();
                if !first
                    .await
                    .expect_err("first shutdown waiter must cancel")
                    .is_cancelled()
                {
                    return Err("first shutdown waiter did not cancel".into());
                }
                let mut second = std::pin::pin!(restart.shutdown());
                let mut started = Some(cancel.second_started);
                return std::future::poll_fn(|cx| {
                    let result = std::future::Future::poll(second.as_mut(), cx);
                    if let Some(started) = started.take() {
                        let _ = started.send(());
                    }
                    result
                })
                .await;
            }
            restart.shutdown_with_progress(progress).await
        });
        // Closing RPC streams can wake foreground redraws. Once the writes
        // are acknowledged, shutdown needs only the owned Tokio task.
        self._runtime
            .block_on(task)
            .map_err(|error| error.to_string())?
    }

    fn drain_pin_writes(
        &mut self,
        restart: &mast_ui::snapshot::WorldRestart,
    ) -> Result<(), String> {
        #[cfg(test)]
        let timeout = self.pin_drain_timeout;
        #[cfg(not(test))]
        let timeout = Duration::from_secs(20);
        let started = Instant::now();
        while self
            .cx
            .update(|cx| restart.pin_writes_pending(&self.shell, cx))?
        {
            #[cfg(test)]
            if let Some(pending) = self.drain_pending.take() {
                let _ = pending.send(());
            }
            #[cfg(test)]
            if let Some(elapsed) = self.advance_pin_ack_clock.take() {
                self.cx.advance_clock(elapsed);
                self.run_ready_ui_tasks();
            }
            if started.elapsed() >= timeout {
                return Err("timed out waiting for sidebar pin acknowledgements".into());
            }
            self.pump(Duration::from_millis(20));
            if started.elapsed() >= timeout {
                return Err("timed out waiting for sidebar pin acknowledgements".into());
            }
        }
        Ok(())
    }

    #[cfg(test)]
    pub(crate) fn restart_owner(&mut self) -> mast_ui::snapshot::WorldRestart {
        self.cx
            .update(|cx| mast_ui::snapshot::world_restart_owner(&self.shell, cx).unwrap())
    }

    #[cfg(test)]
    pub(crate) fn pin_writes_pending(&mut self) -> Result<bool, String> {
        let owner = self.restart_owner();
        self.cx
            .update(|cx| owner.pin_writes_pending(&self.shell, cx))
    }

    fn engine_ready(&mut self, restartable: bool) -> bool {
        self.cx.update(|cx| {
            self.shell.read(cx).fixture_engine_ready(cx)
                && (!restartable
                    || mast_ui::snapshot::world_sidebar_preferences_observed(&self.shell, cx))
        })
    }

    /// Pump until the engine is attached and its first frames have settled.
    fn wait_for_engine(&mut self, limit: Duration, restartable: bool) -> Result<(), String> {
        let started = Instant::now();
        while !self.engine_ready(restartable) {
            if started.elapsed() > limit {
                let status = self.status();
                return Err(format!("engine did not attach in time ({status})"));
            }
            self.pump(Duration::from_millis(20));
        }
        self.settle();
        Ok(())
    }

    /// Let real time pass and tell the test scheduler's clock the same:
    /// its timers (retry backoff, debounces) are virtual and only fire when
    /// the clock is advanced.
    fn pump(&mut self, wall: Duration) {
        std::thread::sleep(wall);
        self.cx.advance_clock(wall);
        self.run_ready_ui_tasks();
    }

    #[track_caller]
    fn run_ready_ui_tasks(&self) {
        #[cfg(not(test))]
        self.cx.run_until_parked();
        #[cfg(test)]
        {
            // The headless dispatcher normally ticks until idle. A task that keeps
            // scheduling work can otherwise spin inside one iteration of settle.
            const MAX_READY_TICKS: usize = 4096;
            for _ in 0..MAX_READY_TICKS {
                if !self.cx.background_executor().tick() {
                    return;
                }
            }
            panic!("headless UI did not park after {MAX_READY_TICKS} scheduler ticks");
        }
    }

    /// Draw once and deliver the next frame. Returns the draw time and how
    /// many `on_next_frame` callbacks ran: a test window has no platform frame
    /// loop, so without this nothing frame-driven (the own-send glide that
    /// scrolls the prompt up and the reply into view, the follow spring) ever
    /// advances.
    fn draw(&mut self) -> (Duration, usize) {
        self.run_ready_ui_tasks();
        let started = Instant::now();
        let ran = self
            .cx
            .update_window(self.window, |_, w, c| {
                // Cached views (the sidebar) reuse their last paint, which
                // carries no a11y nodes or debug bounds; refreshing makes every
                // draw a full one, so the tree is complete. Draw timing is
                // therefore the uncached worst case.
                w.refresh();
                w.draw(c).clear();
                w.simulate_next_frame(c)
            })
            .expect("draw");
        (started.elapsed(), ran)
    }

    fn capture(&mut self) -> Result<Frame, String> {
        let (tree, bounds) = self
            .cx
            .update_window(self.window, |_, w, _| {
                (w.debug_a11y_tree_json(), w.debug_bounds_all())
            })
            .map_err(|e| e.to_string())?;
        let tree = tree.ok_or("a11y tree is unavailable")?;
        let bounds: Vec<(String, Rect)> = bounds
            .iter()
            .map(|(name, b)| (name.clone(), rect_of(b)))
            .collect();
        Frame::parse(&tree, &bounds)
    }

    /// Draw until the tree hash is the same twice (capped), then give engine
    /// replies a few quiet intervals to land; any change restarts the count.
    pub fn settle(&mut self) -> Timing {
        let started = Instant::now();
        let mut timing = Timing::default();
        let mut last = String::new();
        let mut stable = 0;
        let mut quiet = 0;
        let mut still = 0;
        while timing.draws < MAX_DRAWS {
            let (drew, animating) = self.draw();
            timing.draw_ms += drew.as_secs_f64() * 1000.0;
            timing.draws += 1;
            self.frame = self.capture().unwrap_or_default();
            let hash = self.frame.hash();
            if animating > 0 {
                // A frame callback ran (glide, spring): the next draw may move
                // things even when this tree hash matches the last one.
                timing.animated += 1;
                if hash != last {
                    last = hash;
                    still = 0;
                } else {
                    still += 1;
                }
                stable = 0;
                quiet = 0;
                if still >= ANIMATION_QUIET_DRAWS {
                    break;
                }
                self.pump(FRAME_SLEEP);
            } else if hash == last {
                stable += 1;
            } else {
                stable = 0;
                quiet = 0;
                last = hash;
            }
            if stable >= 1 {
                if quiet >= QUIET_CHECKS {
                    break;
                }
                quiet += 1;
                self.pump(QUIET_SLEEP);
            }
        }
        timing.nodes = self.frame.nodes.len();
        timing.wall_ms = started.elapsed().as_secs_f64() * 1000.0;
        timing
    }

    pub fn frame(&self) -> &Frame {
        &self.frame
    }

    /// Shell state line (connection, chats, selection, splash).
    pub fn status(&mut self) -> String {
        let shell = self.shell.clone();
        self.cx.update(|cx| mast_ui::snapshot::world_status(&shell, cx))
    }

    pub fn header(&self) -> String {
        format!(
            "{} frame={} viewport={}x{} nodes={}",
            self.header,
            self.frame.frame_number,
            self.frame.viewport.0 as u32,
            self.frame.viewport.1 as u32,
            self.frame.nodes.len()
        )
    }

    fn pointer(&mut self, locator: &str, button_clicks: &[MouseButton]) -> Result<(), String> {
        let center = |frame: &Frame| -> Result<gpui::Point<gpui::Pixels>, String> {
            let (_, rect) = frame.resolve_with_bounds(locator).map_err(|e| e.to_string())?;
            Ok(point(px(rect[0] + rect[2] / 2.0), px(rect[1] + rect[3] / 2.0)))
        };
        let mut position = center(&self.frame)?;
        let m = Modifiers::default();
        for step in pointer_plan(button_clicks) {
            match step {
                PointerStep::Move => self.dispatch(PlatformInput::MouseMove(MouseMoveEvent {
                    position,
                    pressed_button: None,
                    modifiers: m,
                }))?,
                // Let the hover settle, then press where the element is now:
                // a hover can restyle or move it.
                PointerStep::Settle => {
                    self.settle();
                    let moved = center(&self.frame)?;
                    if moved != position {
                        position = moved;
                        self.dispatch(PlatformInput::MouseMove(MouseMoveEvent {
                            position,
                            pressed_button: None,
                            modifiers: m,
                        }))?;
                        self.settle();
                    }
                }
                PointerStep::Down(button) => self.dispatch(PlatformInput::MouseDown(MouseDownEvent {
                    button,
                    position,
                    modifiers: m,
                    click_count: 1,
                    first_mouse: false,
                }))?,
                PointerStep::Up(button) => self.dispatch(PlatformInput::MouseUp(MouseUpEvent {
                    button,
                    position,
                    modifiers: m,
                    click_count: 1,
                }))?,
            }
        }
        Ok(())
    }

    fn dispatch(&mut self, input: PlatformInput) -> Result<(), String> {
        self.cx
            .update_window(self.window, |_, w, c| {
                w.dispatch_event(input, c);
            })
            .map_err(|e| e.to_string())
    }

    /// Let the restart regression distinguish dispatch from the following settle.
    #[cfg(test)]
    pub(crate) fn dispatch_test_click(&mut self, locator: &str) -> Result<(), String> {
        self.pointer(locator, &[MouseButton::Left])
    }

    /// Resolve against the current frame, so an ambiguous locator fails here
    /// before any input is sent.
    pub fn click(&mut self, locator: &str) -> Result<Timing, String> {
        let started = Instant::now();
        self.pointer(locator, &[MouseButton::Left])?;
        let mut timing = self.settle();
        timing.wall_ms = started.elapsed().as_secs_f64() * 1000.0;
        Ok(timing)
    }

    /// Right-click the element and settle.
    pub fn right_click(&mut self, locator: &str) -> Result<Timing, String> {
        let started = Instant::now();
        self.pointer(locator, &[MouseButton::Right])?;
        let mut timing = self.settle();
        timing.wall_ms = started.elapsed().as_secs_f64() * 1000.0;
        Ok(timing)
    }

    /// Move the pointer over the element (no click) and settle.
    pub fn hover(&mut self, locator: &str) -> Result<Timing, String> {
        let started = Instant::now();
        self.pointer(locator, &[])?;
        let mut timing = self.settle();
        timing.wall_ms = started.elapsed().as_secs_f64() * 1000.0;
        Ok(timing)
    }

    /// Wheel-scroll over the element by `(dx, dy)` pixels and settle.
    pub fn scroll(&mut self, locator: &str, dx: f32, dy: f32) -> Result<Timing, String> {
        let started = Instant::now();
        let (_, rect) = self
            .frame
            .resolve_with_bounds(locator)
            .map_err(|e| e.to_string())?;
        let position = point(px(rect[0] + rect[2] / 2.0), px(rect[1] + rect[3] / 2.0));
        self.cx
            .update_window(self.window, |_, w, c| {
                w.dispatch_event(
                    PlatformInput::MouseMove(MouseMoveEvent {
                        position,
                        pressed_button: None,
                        modifiers: Modifiers::default(),
                    }),
                    c,
                );
                w.dispatch_event(
                    PlatformInput::ScrollWheel(ScrollWheelEvent {
                        position,
                        delta: ScrollDelta::Pixels(point(px(dx), px(dy))),
                        modifiers: Modifiers::default(),
                        touch_phase: TouchPhase::Moved,
                    }),
                    c,
                );
            })
            .map_err(|e| e.to_string())?;
        let mut timing = self.settle();
        timing.wall_ms = started.elapsed().as_secs_f64() * 1000.0;
        Ok(timing)
    }

    fn keystroke(&mut self, keystroke: Keystroke) -> Result<(), String> {
        self.cx
            .update_window(self.window, |_, w, c| {
                w.dispatch_keystroke(keystroke, c);
            })
            .map_err(|e| e.to_string())
    }

    /// Click the element to focus it, then type the text a key at a time.
    pub fn type_text(&mut self, locator: &str, text: &str) -> Result<Timing, String> {
        let started = Instant::now();
        self.pointer(locator, &[MouseButton::Left])?;
        self.settle();
        for ch in text.chars() {
            let keystroke = match ch {
                '\n' => Keystroke::parse("enter").map_err(|e| e.to_string())?,
                '\t' => Keystroke::parse("tab").map_err(|e| e.to_string())?,
                c => Keystroke {
                    modifiers: Modifiers::default(),
                    key: c.to_string(),
                    key_char: Some(c.to_string()),
                },
            };
            self.keystroke(keystroke)?;
        }
        let mut timing = self.settle();
        timing.wall_ms = started.elapsed().as_secs_f64() * 1000.0;
        Ok(timing)
    }

    pub fn key(&mut self, chord: &str) -> Result<Timing, String> {
        let started = Instant::now();
        let platform_chord = mast_ui::settings::platform_combo(chord);
        let keystroke =
            Keystroke::parse(&platform_chord).map_err(|e| format!("bad chord {chord:?}: {e}"))?;
        self.keystroke(keystroke)?;
        let mut timing = self.settle();
        timing.wall_ms = started.elapsed().as_secs_f64() * 1000.0;
        Ok(timing)
    }

    /// Write the current frame as a PNG. Needs `--render` at start.
    pub fn png(&mut self, path: &Path) -> Result<(), String> {
        if !self.render {
            return Err("png needs the renderer: start with `ui-drive start --render`".into());
        }
        self.draw();
        let image = self
            .cx
            .capture_screenshot(self.window)
            .map_err(|e| format!("capture: {e:#}"))?;
        image.save(path).map_err(|e| e.to_string())
    }

    /// The chat declares `await_background` watching a local job, the way a
    /// worker waits on a desktop build.
    pub fn job_wait(&mut self, chat_id: &str, space_id: &str, name: &str, slot: &str) -> Result<Timing, String> {
        let started = Instant::now();
        let engine = self.cx.update(|cx| mast_ui::snapshot::world_engine(&self.shell, cx))?;
        let lease = self._runtime.block_on(engine.mint_agent_token(chat_id, "driver-job-wait", space_id))?;
        let token = lease.token().to_owned();
        let task_engine = engine.clone();
        let (name, slot) = (name.to_owned(), slot.to_owned());
        let task = self._runtime.spawn(async move {
            let _keep_lease = lease;
            let reply: serde_json::Value = task_engine
                .rpc()
                .call(
                    mast_proto::agent_tools::TOOL_CALL_METHOD,
                    serde_json::json!({
                        "token": token,
                        "tool": "await_background",
                        "arguments": {
                            "reason": "nextest --workspace on the desktop",
                            "maxMinutes": 30,
                            "job": { "host": "local", "name": name, "slot": slot },
                        }
                    }),
                )
                .await
                .map_err(|e| format!("await_background failed: {e}"))?;
            Ok::<_, String>(reply)
        });
        let deadline = Instant::now() + Duration::from_secs(10);
        while !task.is_finished() {
            if Instant::now() >= deadline {
                task.abort();
                return Err("await_background timed out".into());
            }
            self.cx.run_until_parked();
            std::thread::sleep(Duration::from_millis(10));
        }
        self._runtime.block_on(task).map_err(|e| format!("await_background panicked: {e}"))??;
        let mut timing = self.settle();
        timing.wall_ms = started.elapsed().as_secs_f64() * 1000.0;
        Ok(timing)
    }

    /// The watched job's completion receipt appears; the engine wakes the chat.
    pub fn job_finish(&mut self, name: &str, dir: &str) -> Result<Timing, String> {
        let started = Instant::now();
        std::fs::write(format!("{dir}/{name}.done"), format!("name={name}\nexit=0\n")).map_err(|e| e.to_string())?;
        let end = Instant::now() + Duration::from_secs(4);
        while Instant::now() < end {
            self.cx.run_until_parked();
            std::thread::sleep(Duration::from_millis(50));
        }
        let _ = std::fs::remove_file(format!("{dir}/{name}.done"));
        let mut timing = self.settle();
        timing.wall_ms = started.elapsed().as_secs_f64() * 1000.0;
        Ok(timing)
    }

    /// Publish an HTML fragment for `chat_id`, call `artifact_render_check`
    /// through the live engine + UI `WatchArtifactRenderRequests` loop, and
    /// validate the W1 compact-reply contract (<= `max_bytes`, local PNG paths
    /// on disk, bounded warnings, no inline image/HTML payload).
    #[allow(clippy::too_many_arguments)]
    pub fn artifact_render_check(
        &mut self,
        chat_id: &str,
        space_id: &str,
        worktree: &Path,
        filename: &str,
        html: &str,
        expect_screenshots: bool,
        max_bytes: usize,
        expect_omitted: bool,
    ) -> Result<Timing, String> {
        let started = Instant::now();
        let engine = self
            .cx
            .update(|cx| mast_ui::snapshot::world_engine(&self.shell, cx))?;
        if !self.driver_artifact_renderer_installed {
            // Stop the default platform-renderer subscription first and wait for
            // the engine to observe 0 subscribers so no request can race into the
            // display-requiring platform renderer inside the sandbox.
            self.cx.update(|cx| {
                mast_ui::snapshot::world_stop_artifact_render_executor(&self.shell, cx);
            });
            self.cx.run_until_parked();
            let drop_deadline = Instant::now() + Duration::from_secs(5);
            loop {
                let count = self._runtime.block_on(engine.render_subscriber_count())?;
                if count == 0 {
                    break;
                }
                if Instant::now() >= drop_deadline {
                    return Err("previous artifact render executor did not unsubscribe in time".into());
                }
                std::thread::sleep(Duration::from_millis(10));
                self.cx.run_until_parked();
            }
            self.cx.update(|cx| {
                mast_ui::snapshot::world_install_driver_artifact_renderer(&self.shell, cx)
            })?;
            self.driver_artifact_renderer_installed = true;
            self.cx.run_until_parked();
            let sub_deadline = Instant::now() + Duration::from_secs(5);
            loop {
                let count = self
                    ._runtime
                    .block_on(engine.render_subscriber_count())?;
                if count >= 1 {
                    break;
                }
                if Instant::now() >= sub_deadline {
                    return Err("UI artifact render executor did not subscribe in time".into());
                }
                std::thread::sleep(Duration::from_millis(10));
                self.cx.run_until_parked();
            }
        }

        let rel_path = Path::new(filename);
        let full_path = worktree.join(rel_path);
        if let Some(parent) = full_path.parent() {
            std::fs::create_dir_all(parent).map_err(|e| format!("create artifact dir: {e}"))?;
        }
        std::fs::write(&full_path, html).map_err(|e| format!("write artifact fixture: {e}"))?;

        let run_id = format!("driver-render-{}", filename.replace('.', "-"));
        let idempotency_key = format!("driver-publish-{}", filename.replace('.', "-"));
        let lease = self
            ._runtime
            .block_on(engine.mint_agent_token(chat_id, &run_id, space_id))?;
        let token = lease.token().to_owned();
        let rel_str = rel_path.to_string_lossy().into_owned();
        let task_engine = engine.clone();

        let call_task = self._runtime.spawn(async move {
            let _keep_lease = lease;
            let rpc = task_engine.rpc();
            let published: serde_json::Value = rpc
                .call(
                    mast_proto::agent_tools::TOOL_CALL_METHOD,
                    serde_json::json!({
                        "token": token,
                        "tool": "artifact_publish",
                        "arguments": {
                            "path": rel_str,
                            "title": "Driver W1 Render Check",
                            "note": "ui-driver scenario",
                            "idempotencyKey": idempotency_key,
                        }
                    }),
                )
                .await
                .map_err(|e| format!("artifact_publish failed: {e}"))?;
            let artifact_id = published["artifactId"]
                .as_str()
                .ok_or_else(|| format!("artifact_publish missing artifactId: {published}"))?
                .to_owned();
            rpc.call(
                mast_proto::agent_tools::TOOL_CALL_METHOD,
                serde_json::json!({
                    "token": token,
                    "tool": "artifact_render_check",
                    "arguments": {
                        "artifactId": artifact_id,
                    }
                }),
            )
            .await
            .map_err(|e| format!("artifact_render_check failed: {e}"))
        });

        let deadline = Instant::now() + Duration::from_secs(15);
        while !call_task.is_finished() {
            if Instant::now() >= deadline {
                call_task.abort();
                return Err("artifact_render_check timed out waiting for UI executor".into());
            }
            self.cx.run_until_parked();
            std::thread::sleep(Duration::from_millis(10));
        }
        let reply: serde_json::Value = self
            ._runtime
            .block_on(call_task)
            .map_err(|e| format!("artifact_render_check task panicked: {e}"))??;

        validate_render_check_reply(&reply, expect_screenshots, max_bytes, expect_omitted)?;
        let mut timing = self.settle();
        timing.wall_ms = started.elapsed().as_secs_f64() * 1000.0;
        Ok(timing)
    }
}

fn contains_forbidden_inline_key(value: &serde_json::Value) -> Option<&'static str> {
    const FORBIDDEN: &[&str] = &["pngBase64", "screenshotPngBase64", "html", "dataUrl"];
    match value {
        serde_json::Value::Object(map) => {
            for (k, v) in map {
                if let Some(&bad) = FORBIDDEN.iter().find(|&&f| f == k) {
                    return Some(bad);
                }
                if let Some(found) = contains_forbidden_inline_key(v) {
                    return Some(found);
                }
            }
            None
        }
        serde_json::Value::Array(items) => items.iter().find_map(contains_forbidden_inline_key),
        _ => None,
    }
}

fn validate_render_check_reply(
    reply: &serde_json::Value,
    expect_screenshots: bool,
    max_bytes: usize,
    expect_omitted: bool,
) -> Result<(), String> {
    let serialized = serde_json::to_vec(reply).map_err(|e| e.to_string())?;
    if serialized.len() > max_bytes {
        return Err(format!(
            "artifact_render_check reply is {} bytes, exceeding {max_bytes}-byte cap",
            serialized.len()
        ));
    }
    if reply["renderUnavailable"] != serde_json::json!(false) {
        return Err(format!("expected renderUnavailable=false, got {reply}"));
    }
    if let Some(bad) = contains_forbidden_inline_key(reply) {
        return Err(format!("reply contained forbidden inline payload key {bad:?}: {reply}"));
    }
    let warnings = reply["warnings"]
        .as_array()
        .ok_or_else(|| format!("reply missing warnings array: {reply}"))?;
    if warnings.len() > 20 {
        return Err(format!("reply returned {} warnings (> 20 cap)", warnings.len()));
    }
    for w in warnings {
        let text = w
            .as_str()
            .ok_or_else(|| format!("warning is not a string: {w}"))?;
        if text.chars().count() > 200 {
            return Err(format!("warning exceeds 200 chars ({}): {text}", text.chars().count()));
        }
    }
    if expect_omitted && reply["warningsOmitted"].as_u64().unwrap_or(0) == 0 {
        return Err(format!("expected warningsOmitted > 0 under budget stress, got {reply}"));
    }
    let screenshots = reply["screenshots"]
        .as_array()
        .ok_or_else(|| format!("reply missing screenshots array: {reply}"))?;
    if expect_screenshots && screenshots.is_empty() {
        return Err(format!("expected at least one local screenshot path, got {reply}"));
    }
    for shot in screenshots {
        let path = shot["path"]
            .as_str()
            .ok_or_else(|| format!("screenshot missing path: {shot}"))?;
        let width = shot["width"].as_u64().unwrap_or(0);
        let height = shot["height"].as_u64().unwrap_or(0);
        let bytes = shot["bytes"].as_u64().unwrap_or(0);
        if width == 0 || height == 0 || bytes == 0 {
            return Err(format!("screenshot metadata invalid: {shot}"));
        }
        let content = std::fs::read(path)
            .map_err(|e| format!("screenshot file {path:?} unreadable: {e}"))?;
        if content.len() as u64 != bytes {
            return Err(format!(
                "screenshot file {path:?} has {} bytes on disk, reply reported {bytes}",
                content.len()
            ));
        }
        if !content.starts_with(b"\x89PNG\r\n\x1a\n") {
            return Err(format!("screenshot file {path:?} is not a PNG"));
        }
    }
    Ok(())
}

/// One stage of a pointer action.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum PointerStep {
    Move,
    /// Draw until the frame is stable, as the platform does between a real
    /// pointer's arrival and its press, and re-resolve the element.
    Settle,
    Down(MouseButton),
    Up(MouseButton),
}

/// The stages of moving to an element and pressing `buttons` there. The
/// window settles after the move and before the first press, and the press
/// goes to the element's position in the settled frame: entering an element
/// can restyle it (a Needs You card highlights its row), and with the renderer
/// on a press dispatched in the same burst as the move was lost, so a collapsed
/// directive card's Review click did nothing (friction f62de2bd). A user's
/// pointer always rests over a button for some frames first.
pub(crate) fn pointer_plan(buttons: &[MouseButton]) -> Vec<PointerStep> {
    let mut steps = vec![PointerStep::Move];
    if !buttons.is_empty() {
        steps.push(PointerStep::Settle);
    }
    for button in buttons {
        steps.push(PointerStep::Down(*button));
        steps.push(PointerStep::Up(*button));
    }
    steps
}

#[cfg(test)]
mod pointer_plan_tests {
    use super::*;

    #[test]
    fn a_click_settles_after_the_move_and_before_the_press() {
        use PointerStep::*;
        assert_eq!(
            pointer_plan(&[MouseButton::Left]),
            [Move, Settle, Down(MouseButton::Left), Up(MouseButton::Left)]
        );
        assert_eq!(
            pointer_plan(&[MouseButton::Right]),
            [Move, Settle, Down(MouseButton::Right), Up(MouseButton::Right)]
        );
        // A hover only moves; the settle that follows draws.
        assert_eq!(pointer_plan(&[]), [Move]);
    }
}
