//! The Overview rail's Daily Briefing rows (mockup 1 A, plan §3): a Global
//! "Briefing" row at the top of Overview with today's date and an open-asks
//! badge, and a "Briefing" row first under each opted-in Space with that
//! Space's asks (drawn by the outline, fed from here). Plain rows with no
//! role stripe (D-68: stripes only on chat and item rows). Hidden until the
//! engine has a Global edition to show.

use std::collections::BTreeMap;

use super::*;
use crate::briefing::BriefingTarget;
use mast_proto::briefing::{AskState, BriefingEditionReply, BriefingRequest};

/// What the rail shows, read once per engine connection.
#[derive(Debug, Clone, Default, PartialEq)]
pub(in crate::shell) struct BriefingRail {
    /// The Global edition's date ("Fri 4 Dec").
    pub date: String,
    /// Open asks across the Global edition.
    pub asks: usize,
    /// Opted-in Spaces by id, with their open asks.
    pub spaces: BTreeMap<String, usize>,
}

impl BriefingRail {
    fn of(reply: &BriefingEditionReply) -> Option<Self> {
        let edition = reply.edition.as_ref()?;
        if edition.sections.is_empty() && edition.spaces.is_empty() {
            return None;
        }
        let open: std::collections::HashSet<&str> =
            edition.asks.iter().filter(|a| a.state == AskState::Open).map(|a| a.key.as_str()).collect();
        let spaces = edition
            .spaces
            .iter()
            .map(|s| (s.space_id.clone(), s.ask_keys.iter().filter(|k| open.contains(k.as_str())).count()))
            .collect();
        Some(Self { date: edition.edition_date.format("%a %-d %b").to_string(), asks: open.len(), spaces })
    }
}

impl Shell {
    /// Read today's Global edition once per connection to decide whether
    /// the rail shows the Briefing rows.
    fn probe_briefing_rail(&mut self, cx: &mut Context<Self>) {
        let Some(engine) = self.state.read(cx).engine().cloned() else {
            return;
        };
        if self.briefing_probe.as_ref().is_some_and(|(probed, _)| probed.same_connection(&engine)) {
            return;
        }
        let request = BriefingRequest::Edition { briefing: BriefingTarget::Global.key(), date: None };
        let params = serde_json::to_value(&request).unwrap_or_default();
        let client = engine.clone();
        let task = cx.spawn(async move |this, cx| {
            let reply = client
                .client()
                .call_as::<BriefingEditionReply>(mast_rpc::methods::BRIEFING, params)
                .await
                .ok();
            this.update(cx, |shell, cx| {
                shell.briefing_rail = reply.as_ref().and_then(BriefingRail::of);
                cx.notify();
            })
            .ok();
        });
        self.briefing_probe = Some((engine, task));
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
    fn the_rail_shows_only_when_there_is_a_global_edition() {
        let mut reply = crate::briefing::fixtures::global();
        let rail = BriefingRail::of(&reply).expect("the fixture has Spaces");
        assert_eq!(rail.asks, 5);
        assert!(!rail.date.is_empty());
        let edition = reply.edition.as_ref().unwrap();
        // Each Space counts only its own open asks.
        for space in &edition.spaces {
            let own = space
                .ask_keys
                .iter()
                .filter(|k| edition.asks.iter().any(|a| &a.key == *k && a.state == AskState::Open))
                .count();
            assert_eq!(rail.spaces.get(&space.space_id), Some(&own), "{}", space.space_name);
        }
        assert_eq!(rail.spaces.len(), 3);
        let edition = reply.edition.as_mut().unwrap();
        edition.sections.clear();
        edition.spaces.clear();
        assert_eq!(BriefingRail::of(&reply), None);
        reply.edition = None;
        assert_eq!(BriefingRail::of(&reply), None);
    }
}
