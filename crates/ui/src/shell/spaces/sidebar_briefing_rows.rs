//! The Overview rail's Daily Briefing rows: "Briefing" (the Global edition)
//! and one row per opted-in Space under it. Plain outline rows with no role
//! stripe (D-68: stripes only on chat and item rows). Hidden until the
//! engine has a Global edition to show.

use super::*;
use crate::briefing::BriefingTarget;
use mast_proto::briefing::{BriefingEditionReply, BriefingRequest};

/// What the rail shows, read once per engine connection.
#[derive(Debug, Clone, Default, PartialEq)]
pub(in crate::shell) struct BriefingRail {
    /// Today's Global summary line ("3 Spaces · 2 need you").
    pub line: String,
    /// `(space id, Space name)` in the Global edition's order.
    pub spaces: Vec<(String, String)>,
}

impl BriefingRail {
    fn of(reply: &BriefingEditionReply) -> Option<Self> {
        let edition = reply.edition.as_ref()?;
        if edition.sections.is_empty() && edition.spaces.is_empty() {
            return None;
        }
        let asks = edition.asks.iter().filter(|a| a.state == mast_proto::briefing::AskState::Open).count();
        let spaces: Vec<(String, String)> = edition
            .spaces
            .iter()
            .map(|s| {
                let name = if s.space_name.trim().is_empty() { s.space_id.clone() } else { s.space_name.clone() };
                (s.space_id.clone(), name)
            })
            .collect();
        let mut parts = Vec::new();
        if !spaces.is_empty() {
            parts.push(format!("{} Space{}", spaces.len(), if spaces.len() == 1 { "" } else { "s" }));
        }
        if asks > 0 {
            parts.push(format!("{asks} need{} you", if asks == 1 { "s" } else { "" }));
        }
        Some(Self { line: parts.join(" \u{b7} "), spaces })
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
        let rail = self.briefing_rail.clone()?;
        let height = crate::work_outline::outline_view::sidebar_row_height(
            self.settings.sidebar_compact,
            crate::ui_style::current(cx).tokens,
            cx,
        );
        let current = (self.route == Route::Briefing)
            .then(|| self.briefing_page.as_ref().map(|p| p.read(cx).target().clone()))
            .flatten();
        let row = |key: String, title: String, summary: String, indent: usize, target: BriefingTarget, cx: &mut Context<Self>| {
            let selected = current.as_ref() == Some(&target);
            let row_theme = crate::components::outline_row_theme(theme, selected);
            crate::components::outline_row(
                SharedString::from(format!("outline-row-{key}")),
                height,
                crate::work_outline::outline_view::OutlineView::indent(indent),
                &row_theme,
            )
            .debug_selector(move || key.clone())
            .cursor_pointer()
            .hover(|el| el.bg(row_theme.element_hover.opacity(0.6)))
            .on_click(cx.listener(move |this, _, window, cx| this.open_briefing(target.clone(), window, cx)))
            .child(crate::work_outline::outline_view::group_body(
                "briefing",
                &title,
                summary,
                row_theme.text,
                &row_theme,
            ))
            .into_any_element()
        };
        let mut list = div().flex().flex_col();
        list = list.child(row("briefing-rail-global".into(), "Briefing".into(), rail.line.clone(), 0, BriefingTarget::Global, cx));
        for (id, name) in &rail.spaces {
            list = list.child(row(
                format!("briefing-rail-space-{id}"),
                name.clone(),
                String::new(),
                1,
                BriefingTarget::Space(id.clone()),
                cx,
            ));
        }
        Some(list.into_any_element())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_rail_shows_only_when_there_is_a_global_edition() {
        let mut reply = crate::briefing::fixtures::global();
        let rail = BriefingRail::of(&reply).expect("the fixture has Spaces");
        assert_eq!(rail.spaces.iter().map(|(_, n)| n.as_str()).collect::<Vec<_>>(), ["Mast", "Personal", "Work"]);
        assert_eq!(rail.line, "3 Spaces \u{b7} 5 need you");
        let edition = reply.edition.as_mut().unwrap();
        edition.sections.clear();
        edition.spaces.clear();
        assert_eq!(BriefingRail::of(&reply), None);
        reply.edition = None;
        assert_eq!(BriefingRail::of(&reply), None);
    }
}
