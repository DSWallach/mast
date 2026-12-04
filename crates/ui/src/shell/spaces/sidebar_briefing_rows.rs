//! The Overview rail's Daily Briefing rows (mockup 1 A, plan §3): a Global
//! "Briefing" row at the top of Overview with the date and an open-asks
//! badge, and a "Briefing" row first under each opted-in Space with that
//! Space's asks (drawn by the outline, fed from here). Plain rows with no
//! role stripe (D-68: stripes only on chat and item rows).
//!
//! The rows come from each Space's own settings and edition, so a Space with
//! `include_in_global` off keeps its row and the rows don't depend on the
//! Global edition. The engine pushes no briefing changes, so the rail is
//! re-read every [`RAIL_REFRESH`], at local midnight, and whenever the
//! connection or the Space list changes.

use std::collections::{BTreeMap, HashSet};
use std::time::Duration;

use chrono::NaiveDate;

use super::*;
use crate::briefing::BriefingTarget;
use mast_proto::briefing::{AskState, BriefingEdition, BriefingEditionReply, BriefingRequest, BriefingSettingsReply};

/// How often the rail re-reads the briefings while the Overview is drawn.
const RAIL_REFRESH: Duration = Duration::from_secs(60);

/// What the rail shows.
#[derive(Debug, Clone, Default, PartialEq)]
pub(in crate::shell) struct BriefingRail {
    /// The Global edition's date ("Fri 4 Dec"), else today's.
    pub date: String,
    /// Open asks across the Global edition.
    pub asks: usize,
    /// Opted-in Spaces by id, with their open asks.
    pub spaces: BTreeMap<String, usize>,
}

fn open_asks(edition: &BriefingEdition) -> usize {
    edition.asks.iter().filter(|a| a.state == AskState::Open).map(|a| a.key.as_str()).collect::<HashSet<_>>().len()
}

impl BriefingRail {
    /// `global` is today's Global edition reply; `spaces` the opted-in
    /// Spaces with each one's open asks. `None` (no rows) when nothing is
    /// opted in and Global has nothing to show.
    fn of(global: Option<&BriefingEditionReply>, spaces: BTreeMap<String, usize>, today: NaiveDate) -> Option<Self> {
        let edition = global.and_then(|reply| reply.edition.as_ref());
        let global_shows = edition.is_some_and(|e| !e.sections.is_empty() || !e.spaces.is_empty());
        if !global_shows && spaces.is_empty() {
            return None;
        }
        let date = edition.map_or(today, |e| e.edition_date);
        Some(Self {
            date: date.format("%a %-d %b").to_string(),
            asks: edition.map_or(0, open_asks),
            spaces,
        })
    }
}

/// What a rail read depends on besides time: re-read when it changes.
#[derive(Debug, Clone, PartialEq)]
struct RailKey {
    today: NaiveDate,
    spaces: Vec<String>,
}

/// The last rail read: its connection and key, and whether its refresh
/// timer has fired.
pub(in crate::shell) struct BriefingProbe {
    engine: crate::state::EngineHandle,
    key: RailKey,
    stale: bool,
    _task: Task<()>,
}

fn local_today() -> NaiveDate {
    chrono::Local::now().date_naive()
}

/// The wait before the next read: [`RAIL_REFRESH`], or less when local
/// midnight comes first.
fn next_refresh() -> Duration {
    let now = chrono::Local::now();
    let midnight = now
        .date_naive()
        .succ_opt()
        .and_then(|d| d.and_hms_opt(0, 0, 1))
        .and_then(|t| t.and_local_timezone(chrono::Local).earliest());
    midnight
        .and_then(|m| (m - now).to_std().ok())
        .map_or(RAIL_REFRESH, |left| left.min(RAIL_REFRESH))
}

impl Shell {
    /// Read the briefings for the rail: today's Global edition, and each
    /// Space's settings and (when enabled) its edition's open asks. Re-reads
    /// when the connection, the date or the Space list changes, and when the
    /// last read's refresh timer has fired.
    fn probe_briefing_rail(&mut self, cx: &mut Context<Self>) {
        let state = self.state.read(cx);
        let Some(engine) = state.engine().cloned() else {
            return;
        };
        let key = RailKey { today: local_today(), spaces: state.spaces.iter().map(|s| s.id.clone()).collect() };
        if self
            .briefing_probe
            .as_ref()
            .is_some_and(|probe| !probe.stale && probe.key == key && probe.engine.same_connection(&engine))
        {
            return;
        }
        let client = engine.clone();
        let space_ids = key.spaces.clone();
        let today = key.today;
        let task = cx.spawn(async move |this, cx| {
            let call = |request: BriefingRequest| {
                let client = client.clone();
                async move {
                    let params = serde_json::to_value(&request).unwrap_or_default();
                    client.client().call(mast_rpc::methods::BRIEFING, params).await.ok()
                }
            };
            let global = call(BriefingRequest::Edition { briefing: BriefingTarget::Global.key(), date: None })
                .await
                .and_then(|v| serde_json::from_value::<BriefingEditionReply>(v).ok());
            let mut spaces = BTreeMap::new();
            for id in space_ids {
                let briefing = BriefingTarget::Space(id.clone()).key();
                let enabled = call(BriefingRequest::Settings { briefing: briefing.clone() })
                    .await
                    .and_then(|v| serde_json::from_value::<BriefingSettingsReply>(v).ok())
                    .is_some_and(|reply| reply.settings.enabled);
                if !enabled {
                    continue;
                }
                let asks = call(BriefingRequest::Edition { briefing, date: None })
                    .await
                    .and_then(|v| serde_json::from_value::<BriefingEditionReply>(v).ok())
                    .and_then(|reply| reply.edition.as_ref().map(open_asks))
                    .unwrap_or(0);
                spaces.insert(id, asks);
            }
            let rail = BriefingRail::of(global.as_ref(), spaces, today);
            let updated = this.update(cx, |shell, cx| {
                if shell.briefing_rail != rail {
                    shell.briefing_rail = rail;
                    cx.notify();
                }
            });
            if updated.is_err() {
                return;
            }
            cx.background_executor().timer(next_refresh()).await;
            this.update(cx, |shell, cx| {
                if let Some(probe) = shell.briefing_probe.as_mut() {
                    probe.stale = true;
                }
                cx.notify();
            })
            .ok();
        });
        self.briefing_probe = Some(BriefingProbe { engine, key, stale: false, _task: task });
    }

    pub(in crate::shell) fn render_overview_briefing_rows(
        &mut self,
        theme: &Theme,
        cx: &mut Context<Self>,
    ) -> Option<AnyElement> {
        self.probe_briefing_rail(cx);
        // Each Space's own row lives in the outline, first under the Space.
        let spaces = self.briefing_rail.as_ref().map(|rail| rail.spaces.clone()).unwrap_or_default();
        if let Some(page) = &self.overview_page {
            page.read(cx).outline_entity().update(cx, |outline, cx| outline.set_briefing_spaces(spaces, cx));
        }
        let rail = self.briefing_rail.clone()?;
        let height = crate::work_outline::outline_view::sidebar_row_height(
            self.settings.sidebar_compact,
            crate::ui_style::current(cx).tokens,
            cx,
        );
        let selected = self.route == Route::Briefing
            && self.briefing_page.as_ref().is_some_and(|p| p.read(cx).target() == &BriefingTarget::Global);
        let row_theme = crate::components::outline_row_theme(theme, selected);
        let key = "briefing-rail-global";
        Some(
            crate::components::outline_row(
                SharedString::from(format!("outline-row-{key}")),
                height,
                crate::work_outline::outline_view::OutlineView::indent(0),
                &row_theme,
            )
            .debug_selector(move || key.into())
            .role(gpui::Role::Button)
            .aria_label(format!("Briefing, {}", rail.date))
            .cursor_pointer()
            .hover(|el| el.bg(row_theme.element_hover.opacity(0.6)))
            .on_click(cx.listener(|this, _, window, cx| this.open_briefing(BriefingTarget::Global, window, cx)))
            .child(crate::briefing::rail_body(key, Some(rail.date.clone()), rail.asks, &row_theme))
            .into_any_element(),
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_global_row_reads_the_global_edition() {
        let reply = crate::briefing::fixtures::global();
        let today = crate::briefing::fixtures::day();
        let rail = BriefingRail::of(Some(&reply), BTreeMap::new(), today).expect("the fixture has Spaces");
        assert_eq!(rail.asks, 5);
        let edition = reply.edition.as_ref().unwrap();
        assert_eq!(rail.date, edition.edition_date.format("%a %-d %b").to_string());
        // The Space rows come from the Spaces, never from the Global edition.
        assert!(rail.spaces.is_empty());
    }

    #[test]
    fn opted_in_spaces_keep_their_rows_when_global_is_empty() {
        let today = crate::briefing::fixtures::day();
        let spaces = BTreeMap::from([("s-mast".to_owned(), 2), ("s-quiet".to_owned(), 0)]);
        let mut reply = crate::briefing::fixtures::global();
        let edition = reply.edition.as_mut().unwrap();
        edition.sections.clear();
        edition.spaces.clear();
        assert_eq!(BriefingRail::of(Some(&reply), BTreeMap::new(), today), None);
        let rail = BriefingRail::of(Some(&reply), spaces.clone(), today).expect("Spaces are opted in");
        assert_eq!(rail.spaces, spaces);
        // No Global edition at all: the row still shows, dated today.
        let rail = BriefingRail::of(None, spaces.clone(), today).expect("Spaces are opted in");
        assert_eq!((rail.asks, rail.date.clone()), (0, today.format("%a %-d %b").to_string()));
        assert_eq!(BriefingRail::of(None, BTreeMap::new(), today), None);
    }

    #[test]
    fn a_space_counts_its_own_open_asks_once() {
        let reply = crate::briefing::fixtures::space();
        let edition = reply.edition.as_ref().unwrap();
        let open: HashSet<&str> =
            edition.asks.iter().filter(|a| a.state == AskState::Open).map(|a| a.key.as_str()).collect();
        assert_eq!(open_asks(edition), open.len());
    }

    #[test]
    fn the_rail_refreshes_within_a_minute() {
        assert!(next_refresh() <= RAIL_REFRESH);
    }
}
