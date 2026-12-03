//! The Token usage page's KPI row, activity ledger and side column (R15,
//! mockup 06-settings). Guided shows six KPIs and every ledger column;
//! Minimal four KPIs and the secondary columns; Compact four KPIs, the
//! narrow ledger and the side column under it.
use super::{OpenUsageChat, TokenUsagePage};
use crate::components::table_parts as table;
use crate::theme::Theme;
use gpui::{Context, Div, SharedString, div, prelude::*, px};
use mast_proto::token_usage::*;

/// The side column's width beside the ledger (mockup `.side`).
const SIDE_WIDTH: f32 = 280.0;

/// The KPI row's figures. `None` is a figure the snapshot can't give.
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct UsageKpis {
    pub total: u64,
    /// Cache reads as a share of the input that reported its cache use.
    pub cache_share: Option<f64>,
    pub output: Option<u64>,
    pub runs: u64,
    /// Tokens spent on failed, cancelled and partial turns.
    pub wasted: u64,
    pub findings: usize,
}

pub(crate) fn usage_kpis(snapshot: &TokenUsageSnapshot) -> UsageKpis {
    let groups = snapshot
        .turn_analysis
        .as_ref()
        .map(|a| a.workflows.as_slice())
        .unwrap_or_default();
    let known: u64 = groups.iter().map(|g| g.cache_known_input).sum();
    let read: u64 = groups.iter().map(|g| g.cache_read).sum();
    let output: u64 = groups.iter().map(|g| g.output).sum();
    UsageKpis {
        total: snapshot.total,
        cache_share: (known > 0).then(|| read as f64 / known as f64),
        output: (!groups.is_empty()).then_some(output),
        runs: snapshot.runs,
        wasted: snapshot.efficiency.failed_tokens + snapshot.efficiency.partial_tokens,
        findings: snapshot.insights.len(),
    }
}

/// `938k`, `1.2M`, `412`.
pub(crate) fn short_count(n: u64) -> String {
    match n {
        0..=9_999 => n.to_string(),
        10_000..=999_999 => format!("{}k", n / 1000),
        _ => format!("{:.1}M", n as f64 / 1_000_000.0),
    }
}

/// `share` of `total` as `12.5%`.
pub(crate) fn share_label(part: u64, total: u64) -> String {
    if total == 0 {
        return "—".into();
    }
    format!("{:.1}%", part as f64 / total as f64 * 100.0)
}

impl TokenUsagePage {
    pub(super) fn render_kpis(
        &self,
        snapshot: &TokenUsageSnapshot,
        theme: &Theme,
    ) -> gpui::Stateful<Div> {
        let behavior = theme.ui_style.behavior;
        let kpis = usage_kpis(snapshot);
        let mut row = table::kpi_row()
            .child(table::kpi_tile(
                theme,
                "Total tokens",
                short_count(kpis.total),
                None,
            ))
            .child(table::kpi_tile(
                theme,
                "Cache read",
                kpis.cache_share
                    .map(|s| format!("{:.0}%", s * 100.0))
                    .unwrap_or_else(|| "—".into()),
                behavior
                    .detail_columns
                    .then(|| SharedString::from("of input with cache reported")),
            ))
            .child(table::kpi_tile(
                theme,
                "Output",
                kpis.output.map(short_count).unwrap_or_else(|| "—".into()),
                None,
            ))
            .child(table::kpi_tile(theme, "Runs", kpis.runs.to_string(), None));
        if behavior.detail_columns {
            row = row
                .child(table::kpi_tile(
                    theme,
                    "Failed or partial",
                    short_count(kpis.wasted),
                    Some(share_label(kpis.wasted, kpis.total).into()),
                ))
                .child(table::kpi_tile(
                    theme,
                    "Findings",
                    kpis.findings.to_string(),
                    Some("on the Efficiency tab".into()),
                ));
        }
        row.id("usage-kpis").debug_selector(|| "usage-kpis".into())
    }

    /// The Overview's activity ledger: one row per activity, most tokens
    /// first; clicking one filters the page to it.
    pub(super) fn render_ledger(
        &self,
        snapshot: &TokenUsageSnapshot,
        theme: &Theme,
        cx: &mut Context<Self>,
    ) -> gpui::Stateful<Div> {
        let behavior = theme.ui_style.behavior;
        let mut header = table::table_header(theme)
            .child(table::cell(None).child("Activity"))
            .child(table::num_cell(theme, 56.0).child("Runs"))
            .child(table::num_cell(theme, 80.0).child("Tokens"));
        if behavior.secondary_columns {
            header = header.child(table::num_cell(theme, 64.0).child("Share"));
        }
        if behavior.detail_columns {
            header = header.child(table::cell(Some(120.0)).child(""));
        }
        let mut ledger = table::data_table(theme)
            .id("usage-ledger")
            .debug_selector(|| "usage-ledger".into())
            .child(header);
        if snapshot.activities.is_empty() {
            ledger = ledger.child(
                div()
                    .p(px(10.0))
                    .text_color(theme.text_muted)
                    .child("No activities match these filters."),
            );
        }
        let top = snapshot.activities.first().map_or(0, |g| g.tokens);
        for (i, g) in snapshot.activities.iter().enumerate() {
            let activity = g.label.clone();
            let selected = self.query.activity.as_deref() == Some(g.label.as_str());
            let mut row = table::table_row(theme, selected)
                .id(SharedString::from(format!("usage-activity-{i}")))
                .debug_selector(move || format!("usage-activity-{i}"))
                .cursor_pointer()
                .on_click(cx.listener(move |this, _, _, cx| {
                    this.query.activity = Some(activity.clone());
                    this.reset(cx);
                }))
                .child(table::cell(None).child(g.label.clone()))
                .child(table::num_cell(theme, 56.0).child(g.runs.to_string()))
                .child(table::num_cell(theme, 80.0).child(short_count(g.tokens)));
            if behavior.secondary_columns {
                row = row.child(
                    table::num_cell(theme, 64.0)
                        .text_color(theme.text_muted)
                        .child(share_label(g.tokens, snapshot.total)),
                );
            }
            if behavior.detail_columns {
                let width = if top == 0 {
                    0.0
                } else {
                    g.tokens as f32 / top as f32
                };
                row = row.child(
                    table::cell(Some(120.0)).child(
                        div()
                            .h(px(4.0))
                            .w_full()
                            .rounded_full()
                            .bg(theme.border)
                            .child(
                                div()
                                    .h_full()
                                    .rounded_full()
                                    .bg(theme.accent)
                                    .w(gpui::relative(width)),
                            ),
                    ),
                );
            }
            ledger = ledger.child(row);
        }
        ledger
    }

    /// The side column: tokens by execution role, then the top efficiency
    /// findings (the Efficiency tab has the rest).
    pub(super) fn render_side(
        &self,
        snapshot: &TokenUsageSnapshot,
        theme: &Theme,
        cx: &mut Context<Self>,
    ) -> Div {
        let behavior = theme.ui_style.behavior;
        let mut roles = table::data_table(theme).child(
            table::table_header(theme)
                .child(table::cell(None).child("By role"))
                .child(table::num_cell(theme, 72.0).child("Tokens")),
        );
        for g in &snapshot.roles {
            roles = roles.child(
                table::table_row(theme, false)
                    .child(table::cell(None).child(g.label.clone()))
                    .child(table::num_cell(theme, 72.0).child(short_count(g.tokens))),
            );
        }
        let mut findings = table::data_table(theme).child(
            table::table_header(theme)
                .child(table::cell(None).child("Efficiency findings"))
                .child(table::num_cell(theme, 40.0).child(snapshot.insights.len().to_string())),
        );
        if snapshot.insights.is_empty() {
            findings = findings.child(
                div()
                    .p(px(10.0))
                    .text_color(theme.text_muted)
                    .child("No findings for these filters."),
            );
        }
        for (i, insight) in snapshot.insights.iter().take(3).enumerate() {
            let chat = insight.example_chat_id.clone();
            findings = findings.child(
                table::table_row(theme, false)
                    .id(SharedString::from(format!("usage-finding-{i}")))
                    .cursor_pointer()
                    .on_click(cx.listener(move |_, _, _, cx| cx.emit(OpenUsageChat(chat.clone()))))
                    .child(table::cell(None).child(insight.label.clone()))
                    .child(
                        table::num_cell(theme, 40.0)
                            .text_color(theme.text_muted)
                            .child(format!("×{}", insight.occurrences)),
                    ),
            );
        }
        div()
            .flex()
            .flex_col()
            .gap(px(10.0))
            .when(behavior.secondary_columns, |el| {
                el.flex_none().w(px(SIDE_WIDTH))
            })
            .when(!behavior.secondary_columns, |el| el.w_full())
            .child(roles)
            .child(findings)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn group(cache_known_input: u64, cache_read: u64, output: u64) -> TurnGroup {
        TurnGroup {
            cache_known_input,
            cache_read,
            output,
            ..Default::default()
        }
    }

    #[test]
    fn kpis_sum_the_turn_groups_and_leave_unreported_figures_empty() {
        let mut snapshot = TokenUsageSnapshot {
            total: 938_000,
            runs: 32,
            ..Default::default()
        };
        snapshot.efficiency.failed_tokens = 150_000;
        snapshot.efficiency.partial_tokens = 28_000;
        let kpis = usage_kpis(&snapshot);
        assert_eq!(kpis.cache_share, None);
        assert_eq!(kpis.output, None);
        assert_eq!(kpis.wasted, 178_000);
        snapshot.turn_analysis = Some(TurnAnalysis {
            workflows: vec![
                group(600_000, 450_000, 20_000),
                group(200_000, 50_000, 5_000),
            ],
            ..Default::default()
        });
        let kpis = usage_kpis(&snapshot);
        assert_eq!(kpis.cache_share, Some(0.625));
        assert_eq!(kpis.output, Some(25_000));
    }

    #[test]
    fn counts_shorten_to_k_and_m() {
        assert_eq!(short_count(412), "412");
        assert_eq!(short_count(938_000), "938k");
        assert_eq!(short_count(1_240_000), "1.2M");
        assert_eq!(share_label(210_000, 938_000), "22.4%");
        assert_eq!(share_label(1, 0), "—");
    }
}
