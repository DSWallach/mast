//! The Daily Briefing page (P3): the Global roll-up and each Space's
//! edition, read through the `Briefing` RPC's `edition` read.
//!
//! [`view`] turns an edition into display strings and [`links`] checks a
//! link at click; both are pure. [`render`] draws the page with the shared
//! components and theme tokens. Section rows carry a status badge, never a
//! role stripe (D-68: stripes only on chat and item rows).

pub mod fixtures;
pub(crate) mod links;
mod render;
pub(crate) use render::rail_body;
pub(crate) mod view;

use std::collections::HashSet;

use chrono::NaiveDate;
use gpui::{Context, Entity, EventEmitter, FocusHandle, Task};
use mast_proto::briefing::{BriefingEditionReply, BriefingRequest};
use mast_rpc::methods;

use crate::state::EngineHandle;
use crate::state::AppState;

/// Which briefing the page shows.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub enum BriefingTarget {
    Global,
    Space(String),
}

impl BriefingTarget {
    /// The `briefing` key of the RPC: "global" or "space:<id>".
    pub fn key(&self) -> String {
        match self {
            Self::Global => mast_proto::briefing::GLOBAL_BRIEFING_KEY.to_owned(),
            Self::Space(id) => format!("{}{id}", mast_proto::briefing::SPACE_BRIEFING_KEY_PREFIX),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum BriefingPageEvent {
    /// Open another briefing (a Space row on the Global page).
    Open(BriefingTarget),
    /// A `mast-artifact:` link or a report's "Open full report".
    OpenArtifact(String),
    /// "Don't ask again for this host": add it to the trusted hosts.
    TrustHost(String),
    /// A task's Run history on its execution device.
    OpenRunHistory { task_id: String, device_id: String },
}

pub struct BriefingPage {
    state: Entity<AppState>,
    target: BriefingTarget,
    /// The day shown; `None` is today in the briefing's zone.
    date: Option<NaiveDate>,
    reply: Option<BriefingEditionReply>,
    loading: bool,
    error: Option<String>,
    open_sections: HashSet<String>,
    open_quiet_groups: HashSet<String>,
    quiet_open: bool,
    day_menu_open: bool,
    confirm: Option<links::Confirm>,
    toast: Option<String>,
    trusted_hosts: Vec<String>,
    quiet_focus: FocusHandle,
    connection: Option<EngineHandle>,
    /// Fixture pages never call the engine.
    offline: bool,
    /// Fixture pages greet at a fixed hour, so a sheet doesn't change with the time it was rendered.
    fixed_hour: Option<u32>,
    fetch: Option<Task<()>>,
    /// Re-renders the page when the greeting's hour boundary passes.
    greeting_timer: Option<Task<()>>,
    /// Re-reads the edition every minute and just after local midnight, so
    /// an open page moves to the new day's edition on its own.
    refresh_timer: Option<Task<()>>,
    _observe: Option<gpui::Subscription>,
}

impl EventEmitter<BriefingPageEvent> for BriefingPage {}

impl BriefingPage {
    pub fn new(state: Entity<AppState>, target: BriefingTarget, trusted_hosts: Vec<String>, cx: &mut Context<Self>) -> Self {
        let connection = state.read(cx).engine().cloned();
        let observe = cx.observe(&state, |this: &mut Self, state, cx| {
            let next = state.read(cx).engine().cloned();
            let changed = match (&this.connection, &next) {
                (Some(a), Some(b)) => !a.same_connection(b),
                (None, None) => false,
                _ => true,
            };
            if changed {
                this.connection = next;
                this.refresh(cx);
            }
        });
        let mut page = Self::blank(state, target, trusted_hosts, cx);
        page.connection = connection;
        page._observe = Some(observe);
        page.refresh(cx);
        page.schedule_greeting(cx);
        page.schedule_refresh(cx);
        page
    }

    fn blank(state: Entity<AppState>, target: BriefingTarget, trusted_hosts: Vec<String>, cx: &mut Context<Self>) -> Self {
        Self {
            state,
            target,
            date: None,
            reply: None,
            loading: false,
            error: None,
            open_sections: HashSet::new(),
            open_quiet_groups: HashSet::new(),
            quiet_open: false,
            day_menu_open: false,
            confirm: None,
            toast: None,
            trusted_hosts,
            quiet_focus: cx.focus_handle().tab_stop(true).tab_index(0),
            connection: None,
            offline: false,
            fixed_hour: None,
            fetch: None,
            greeting_timer: None,
            refresh_timer: None,
            _observe: None,
        }
    }

    /// A page over a fixed reply, for previews and tests: no engine calls.
    pub fn fixture(state: Entity<AppState>, reply: BriefingEditionReply, cx: &mut Context<Self>) -> Self {
        let target = match mast_proto::briefing::BriefingScope::space_id_from_key(&reply.briefing) {
            Some(id) => BriefingTarget::Space(id.to_owned()),
            None => BriefingTarget::Global,
        };
        let mut page = Self::blank(state, target, Vec::new(), cx);
        page.offline = true;
        page.fixed_hour = Some(7);
        page.date = Some(reply.date);
        page.reply = Some(reply);
        page
    }

    pub fn target(&self) -> &BriefingTarget {
        &self.target
    }

    /// Show another briefing (today), keeping nothing of the last one open.
    pub fn show(&mut self, target: BriefingTarget, cx: &mut Context<Self>) {
        if self.target != target {
            self.target = target;
            self.date = None;
            self.reply = None;
            self.reset_open_state();
        }
        self.refresh(cx);
    }

    /// Take the saved trusted hosts again (the page holds its own copy).
    pub fn set_trusted_hosts(&mut self, hosts: Vec<String>) {
        self.trusted_hosts = hosts;
    }

    fn reset_open_state(&mut self) {
        self.open_sections.clear();
        self.open_quiet_groups.clear();
        self.quiet_open = false;
        self.day_menu_open = false;
        self.confirm = None;
        self.toast = None;
    }

    pub fn set_date(&mut self, date: Option<NaiveDate>, cx: &mut Context<Self>) {
        self.date = date;
        self.day_menu_open = false;
        self.reset_open_state();
        self.refresh(cx);
    }

    pub fn refresh(&mut self, cx: &mut Context<Self>) {
        if self.offline {
            cx.notify();
            return;
        }
        let Some(engine) = self.state.read(cx).engine().cloned() else {
            self.error = Some("The engine isn't connected.".into());
            cx.notify();
            return;
        };
        let request = BriefingRequest::Edition { briefing: self.target.key(), date: self.date };
        let params = serde_json::to_value(&request).unwrap_or_default();
        let target = self.target.clone();
        let date = self.date;
        self.loading = true;
        self.fetch = Some(cx.spawn(async move |this, cx| {
            let result = engine
                .client()
                .call_as::<BriefingEditionReply>(methods::BRIEFING, params)
                .await
                .map_err(|e| e.to_string());
            this.update(cx, |page, cx| {
                if page.target != target || page.date != date {
                    return;
                }
                page.loading = false;
                match result {
                    Ok(reply) => {
                        page.error = None;
                        page.reply = Some(reply);
                    }
                    Err(error) => page.error = Some(format!("The briefing couldn't be read: {error}")),
                }
                cx.notify();
            })
            .ok();
        }));
        cx.notify();
    }

    /// Re-read the edition every minute and just after local midnight. The
    /// engine pushes no briefing changes, so this is how an open page picks
    /// up new runs and, at the rollover, today's edition. Skipped while a
    /// read is still in flight.
    fn schedule_refresh(&mut self, cx: &mut Context<Self>) {
        let (hour, minute, second) = view::local_hour(chrono::Utc::now());
        let wait = view::ms_until_refresh(hour, minute, second);
        self.refresh_timer = Some(cx.spawn(async move |this, cx| {
            cx.background_executor().timer(std::time::Duration::from_millis(wait)).await;
            this.update(cx, |page, cx| {
                if !page.loading {
                    page.refresh(cx);
                }
                page.schedule_refresh(cx);
            })
            .ok();
        }));
    }

    /// Re-render when the greeting's hour boundary (05:00, 12:00, 17:00)
    /// passes, so it changes on its own. The wait is capped at a minute so a
    /// timer that slept through a suspend can't leave a stale greeting.
    fn schedule_greeting(&mut self, cx: &mut Context<Self>) {
        let (hour, minute, second) = view::local_hour(chrono::Utc::now());
        let wait = view::ms_until_greeting_changes(hour, minute, second).min(view::MAX_WAIT_MS);
        self.greeting_timer = Some(cx.spawn(async move |this, cx| {
            cx.background_executor().timer(std::time::Duration::from_millis(wait)).await;
            this.update(cx, |page, cx| {
                cx.notify();
                page.schedule_greeting(cx);
            })
            .ok();
        }));
    }

    fn toggle_section(&mut self, key: &str, cx: &mut Context<Self>) {
        if !self.open_sections.remove(key) {
            self.open_sections.insert(key.to_owned());
        }
        cx.notify();
    }

    fn toggle_quiet(&mut self, cx: &mut Context<Self>) {
        self.quiet_open = !self.quiet_open;
        cx.notify();
    }

    fn toggle_quiet_group(&mut self, key: &str, cx: &mut Context<Self>) {
        if !self.open_quiet_groups.remove(key) {
            self.open_quiet_groups.insert(key.to_owned());
        }
        cx.notify();
    }

    /// A link was clicked: check it again before anything opens.
    fn activate_link(&mut self, url: &str, text: &str, cx: &mut Context<Self>) {
        match links::check(url, text, &self.trusted_hosts) {
            links::LinkDecision::Blocked { reason } => self.toast = Some(reason),
            links::LinkDecision::OpenInMast { url } => cx.emit(BriefingPageEvent::OpenArtifact(url)),
            links::LinkDecision::Open { url } => cx.open_url(&url),
            links::LinkDecision::Confirm(confirm) => self.confirm = Some(confirm),
        }
        cx.notify();
    }

    /// Link routing for Markdown digest bodies: the renderer hands each click
    /// (not Copy) to [`Self::activate_link`]; nothing reaches the opener directly.
    fn body_link_ui(&self, cx: &mut Context<Self>) -> crate::markdown::render::LinkUi {
        let page = cx.entity().downgrade();
        crate::markdown::render::LinkUi {
            source_session: None,
            handler: std::rc::Rc::new(move |activation, _, cx| {
                let target = &activation.target;
                page.update(cx, |page, cx| page.activate_link(&target.original, &target.label, cx)).ok();
                crate::markdown::render::LinkOutcome::Internal
            }),
        }
    }

    fn confirm_open(&mut self, trust: bool, cx: &mut Context<Self>) {
        let Some(confirm) = self.confirm.take() else { return };
        if trust && confirm.can_trust && links::trust(&mut self.trusted_hosts, &confirm.host) {
            cx.emit(BriefingPageEvent::TrustHost(confirm.host.clone()));
        }
        cx.open_url(&confirm.url);
        cx.notify();
    }

    fn copy_confirm(&mut self, cx: &mut Context<Self>) {
        if let Some(confirm) = &self.confirm {
            cx.write_to_clipboard(gpui::ClipboardItem::new_string(confirm.url.clone()));
            self.toast = Some("Link copied.".into());
        }
        cx.notify();
    }

    /// For tests and previews: open a section, the Quiet line, or a link's confirm.
    pub fn open_for_preview(&mut self, sections: &[&str], quiet: bool, link: Option<(&str, &str)>, cx: &mut Context<Self>) {
        self.open_sections.extend(sections.iter().map(|s| (*s).to_owned()));
        self.quiet_open = quiet;
        if let Some((url, text)) = link
            && let links::LinkDecision::Confirm(confirm) = links::check(url, text, &self.trusted_hosts)
        {
            self.confirm = Some(confirm);
        }
        cx.notify();
    }
}

#[cfg(test)]
mod page_tests;
