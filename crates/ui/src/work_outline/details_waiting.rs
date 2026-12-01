//! The Waiting section of Work Item Details: park an item until a date.
//! A child module of `details_panel`, so it uses the surface's private state
//! directly.
use gpui::{AnyElement, Context, SharedString, Window, div, prelude::*};
use mast_proto::{FieldPatch, WorkItemChanges, WorkItemView, WorkOutlineSnapshot};

use super::WorkItemDetails;
use crate::components::SummaryChip;
use crate::theme::Theme;

/// "Dec 3, 2026" in the local time zone.
pub(super) fn day_label(millis: i64) -> String {
    chrono::DateTime::from_timestamp_millis(millis)
        .map(|date| date.with_timezone(&chrono::Local).format("%b %-d, %Y").to_string())
        .unwrap_or_default()
}

impl WorkItemDetails {
    fn set_waiting_until(&mut self, until: Option<i64>, cx: &mut Context<Self>) {
        self.update_item("waiting", WorkItemChanges {
            waiting_until: until.map_or(FieldPatch::Clear, FieldPatch::Set),
            waiting_reason: if until.is_none() { FieldPatch::Clear } else { FieldPatch::Unchanged },
            ..Default::default()
        }, cx, |_| {});
    }

    fn save_waiting_date(&mut self, cx: &mut Context<Self>) {
        use chrono::TimeZone;
        let text = self.waiting_input.read(cx).text().trim().to_owned();
        let until = chrono::NaiveDate::parse_from_str(&text, "%Y-%m-%d").ok()
            .and_then(|date| date.and_hms_opt(9, 0, 0))
            .and_then(|date| chrono::Local.from_local_datetime(&date).single())
            .map(|date| date.timestamp_millis());
        if let Some(until) = until { self.set_waiting_until(Some(until), cx); }
        else { self.error = Some("Enter a date as YYYY-MM-DD".into()); cx.notify(); }
    }

    /// Tomorrow, 1 week, Clear and a custom date.
    pub(super) fn render_waiting_section(
        &mut self,
        item: &WorkItemView,
        _snapshot: &WorkOutlineSnapshot,
        theme: &Theme,
        window: &Window,
        cx: &mut Context<Self>,
    ) -> Option<AnyElement> {
        let summary: Vec<SummaryChip> = item
            .waiting_until
            .map(|until| SummaryChip::neutral(day_label(until)))
            .into_iter()
            .collect();
        let focused = gpui::Focusable::focus_handle(self.waiting_input.read(cx), cx).is_focused(window);
        Some(self.section("waiting", "Waiting", summary, false, theme, cx, move |this, cx| {
            crate::components::outline_section("work-item-waiting-control", theme)
                .when_some(item.waiting_until, |el, until| {
                    let reason = item.waiting_reason.as_deref().filter(|reason| !reason.is_empty())
                        .map(|reason| format!(" · {reason}")).unwrap_or_default();
                    el.child(div().text_color(theme.text_muted).child(SharedString::from(format!("{}{reason}", day_label(until)))))
                })
                .child(crate::components::outline_action_row(theme)
                    .child(crate::work_outline::hints::details_button("waiting-tomorrow", "Tomorrow", theme).debug_selector(|| "waiting-tomorrow".into()).on_click(cx.listener(|this, _, _, cx| this.set_waiting_until(Some(chrono::Utc::now().timestamp_millis() + 86_400_000), cx))))
                    .child(crate::work_outline::hints::details_button("waiting-week", "1 week", theme).on_click(cx.listener(|this, _, _, cx| this.set_waiting_until(Some(chrono::Utc::now().timestamp_millis() + 604_800_000), cx))))
                    .child(crate::work_outline::hints::details_button("waiting-clear", "Clear", theme).on_click(cx.listener(|this, _, _, cx| this.set_waiting_until(None, cx))))
                )
                .child(crate::components::outline_action_row(theme).child(crate::components::outline_date_input_frame(&this.waiting_input, theme, focused))
                    .child(crate::work_outline::hints::details_button("waiting-custom", "Set date", theme).on_click(cx.listener(|this, _, _, cx| this.save_waiting_date(cx)))))
                .into_any_element()
        }))
    }
}
