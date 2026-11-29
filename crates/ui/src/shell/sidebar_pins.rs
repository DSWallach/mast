//! Optimistic pin/section writes are an overlay, never the authoritative watch state.
//! Serialize drops per attachment; old replies cannot undo a newer drop/profile.

use super::*;
use crate::state::EngineHandle;
use mast_proto::{SidebarPinChange, SidebarPreferencesState};
use std::collections::VecDeque;

pub(super) struct PendingSidebarPins {
    pub id: u64,
    pub profile_key: String,
    pub engine: EngineHandle,
    pub queue: VecDeque<SidebarPinChange>,
    pub unconfirmed: bool,
}

impl PendingSidebarPins {
    pub(super) fn optimistic_edits(&self) -> impl ExactSizeIterator<Item = &SidebarPinChange> {
        // An unconfirmed head still orders the requests but no longer
        // contributes to the optimistic overlay.
        self.queue.iter().skip(usize::from(self.unconfirmed))
    }
}

pub(super) fn preferences_reply(
    value: serde_json::Value,
) -> Result<SidebarPreferencesState, String> {
    serde_json::from_value(value.get("sidebarPreferences").cloned().unwrap_or_default())
        .map_err(|_| "The engine did not confirm the sidebar changes".into())
}

impl Shell {
    fn set_pin_write_notice(&mut self, message: SharedString) {
        self.sidebar_pin_write_notice = Some(message.clone());
        self.sidebar_notice = Some(message);
    }

    fn clear_pin_write_notice(&mut self) {
        if self.sidebar_notice == self.sidebar_pin_write_notice {
            self.sidebar_notice = None;
        }
        self.sidebar_pin_write_notice = None;
    }

    fn pin_write_is_current(&self, pending: &PendingSidebarPins, cx: &App) -> bool {
        self.active_sidebar_pin_profile_key(cx).as_ref() == Some(&pending.profile_key)
            && self
                .state
                .read(cx)
                .engine()
                .is_some_and(|engine| engine.same_connection(&pending.engine))
    }

    pub(super) fn optimistic_sidebar_pins(&self, cx: &App) -> Option<Vec<String>> {
        let pending = self
            .sidebar_pin_write
            .as_ref()
            .filter(|pending| self.pin_write_is_current(pending, cx))?;
        let edits = pending.optimistic_edits();
        if edits.len() == 0 {
            return None;
        }
        let mut pins = self
            .state
            .read(cx)
            .sidebar_preferences
            .pinned_session_ids
            .clone();
        for change in edits {
            change.project(&mut pins);
        }
        Some(pins)
    }

    pub(super) fn discard_stale_sidebar_pin_writes(&mut self, cx: &App) {
        if self
            .sidebar_pin_write
            .as_ref()
            .is_some_and(|pending| !self.pin_write_is_current(pending, cx))
        {
            self.sidebar_pin_write = None;
            #[cfg(feature = "ui-driver")]
            {
                self.sidebar_pin_restart_error =
                    Some("Engine changed while sidebar writes were pending".into());
            }
        }
    }

    #[cfg(feature = "ui-driver")]
    pub(crate) fn fixture_freeze_pin_writes(&mut self, frozen: bool) {
        self.sidebar_pin_restart_frozen = frozen;
        if !frozen {
            // The failed attempt has reported this batch error. A new attempt
            // still waits for pending work and observes any subsequent failure.
            self.sidebar_pin_restart_error = None;
        }
    }

    #[cfg(feature = "ui-driver")]
    pub(crate) fn fixture_pin_writes_pending(&self) -> Result<bool, String> {
        if let Some(error) = &self.sidebar_pin_restart_error {
            return Err(error.to_string());
        }
        Ok(self.sidebar_pin_write.is_some())
    }

    pub(super) fn queue_sidebar_pin_write(
        &mut self,
        profile_key: String,
        change: SidebarPinChange,
        cx: &mut Context<Self>,
    ) -> bool {
        #[cfg(feature = "ui-driver")]
        if self.sidebar_pin_restart_frozen {
            return false;
        }
        self.discard_stale_sidebar_pin_writes(cx);
        let Some(engine) = self.state.read(cx).engine().cloned() else {
            self.set_pin_write_notice("Engine not connected. Sidebar was not changed.".into());
            cx.notify();
            return false;
        };
        if let Some(pending) = &mut self.sidebar_pin_write {
            #[cfg(feature = "ui-driver")]
            let can_queue_behind_unconfirmed = engine.owns_driver_engine();
            #[cfg(not(feature = "ui-driver"))]
            let can_queue_behind_unconfirmed = false;
            if pending.unconfirmed && !can_queue_behind_unconfirmed {
                self.set_pin_write_notice(
                    "Waiting for the engine to confirm the previous sidebar change.".into(),
                );
                cx.notify();
                return false;
            }
            pending.queue.push_back(change);
            cx.notify();
            return true;
        }
        #[cfg(feature = "ui-driver")]
        {
            self.sidebar_pin_restart_error = None;
        }
        self.sidebar_pin_write_generation += 1;
        let id = self.sidebar_pin_write_generation;
        self.sidebar_pin_write = Some(PendingSidebarPins {
            id,
            profile_key,
            engine: engine.clone(),
            queue: VecDeque::from([change.clone()]),
            unconfirmed: false,
        });
        // Detached from generic sidebar mutations: rename/archive must not
        // cancel a pin write, and rapid drops must reach the engine in order.
        cx.spawn(async move |this, cx| {
            let mut next = change;
            loop {
                let request = engine.client().call(
                    methods::MUTATE,
                    serde_json::json!({
                        "op": "changeSidebarPin", "change": next,
                    }),
                );
                let deadline = cx.background_executor().timer(Duration::from_secs(20));
                let result =
                    match futures::future::select(Box::pin(request), Box::pin(deadline)).await {
                        futures::future::Either::Left((result, _)) => result
                            .map_err(|error| error.to_string())
                            .and_then(preferences_reply),
                        futures::future::Either::Right((_, request)) => {
                            // The old request may still run. Do not send a later
                            // intent whose execution order is uncertain.
                            this.update(cx, |shell, cx| shell.mark_pin_write_unconfirmed(id, cx))
                                .ok();
                            // Keep observing the original request so no later
                            // drop can overtake it on the wire.
                            request
                                .await
                                .map_err(|error| error.to_string())
                                .and_then(preferences_reply)
                        }
                    };
                let queued = this
                    .update(cx, |shell, cx| {
                        shell.finish_sidebar_pin_write(id, result, cx)
                    })
                    .ok()
                    .flatten();
                let Some(queued) = queued else { break };
                next = queued;
            }
        })
        .detach();
        cx.notify();
        true
    }

    pub(super) fn finish_sidebar_pin_write(
        &mut self,
        id: u64,
        result: Result<SidebarPreferencesState, String>,
        cx: &mut Context<Self>,
    ) -> Option<SidebarPinChange> {
        self.discard_stale_sidebar_pin_writes(cx);
        if self
            .sidebar_pin_write
            .as_ref()
            .is_none_or(|pending| pending.id != id)
        {
            return None;
        }
        let imported_profile = if result.is_ok() {
            self.sidebar_pin_write.as_ref().and_then(|pending| {
                matches!(
                    pending.queue.front(),
                    Some(SidebarPinChange::Section {
                        change: mast_proto::SidebarSectionChange::Import { .. }
                    })
                )
                .then(|| pending.profile_key.clone())
            })
        } else {
            None
        };
        match result {
            Ok(value) => {
                self.clear_pin_write_notice();
                self.state.update(cx, |state, cx| {
                    if state.apply_sidebar_preferences(value) {
                        cx.notify();
                    }
                });
            }
            Err(error) => {
                let notice: SharedString = format!("Couldn't save sidebar changes: {error}").into();
                #[cfg(feature = "ui-driver")]
                {
                    self.sidebar_pin_restart_error = Some(notice.clone());
                }
                self.set_pin_write_notice(notice);
            }
        }
        if let Some(profile) = imported_profile {
            // The engine durably owns these rows (including its offline outbox).
            self.settings.sidebar_sections_by_profile.remove(&profile);
            self.schedule_save(cx);
        }
        let pending = self.sidebar_pin_write.as_mut().unwrap();
        pending.queue.pop_front();
        pending.unconfirmed = false;
        let next = pending.queue.front().cloned();
        if next.is_none() {
            // Removing the overlay reveals the latest watch/ack, not a stale
            // pre-drag backup that could erase a concurrent remote update.
            self.sidebar_pin_write = None;
        }
        cx.notify();
        next
    }

    pub(super) fn mark_pin_write_unconfirmed(&mut self, id: u64, cx: &mut Context<Self>) {
        self.discard_stale_sidebar_pin_writes(cx);
        if self
            .sidebar_pin_write
            .as_ref()
            .is_some_and(|pending| pending.id == id)
        {
            let pending = self.sidebar_pin_write.as_mut().unwrap();
            pending.unconfirmed = true;
            #[cfg(feature = "ui-driver")]
            let can_queue_behind_unconfirmed = pending.engine.owns_driver_engine();
            #[cfg(not(feature = "ui-driver"))]
            let can_queue_behind_unconfirmed = false;
            pending.queue.truncate(usize::from(can_queue_behind_unconfirmed));
            #[cfg(feature = "ui-driver")]
            {
                self.sidebar_pin_restart_error = Some("Sidebar write was not confirmed".into());
            }
            let notice = if can_queue_behind_unconfirmed {
                "Couldn't confirm sidebar changes. Queued edits were cancelled. New edits will wait for the engine's reply."
            } else {
                "Couldn't confirm sidebar changes. Queued edits were cancelled; waiting for the engine before allowing more changes."
            };
            self.set_pin_write_notice(notice.into());
            cx.notify();
        }
    }
}
