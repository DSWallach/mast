//! The Accounts page's strip of usage windows that gate launches (R15,
//! mockup 06-settings): one tile per active account's window, with its
//! reset and the cap it is held to. Guided shows six tiles; Minimal and
//! Compact four. More windows than fit end in a "+N" tile.
use super::format_reset;
use crate::components::table_parts as table;
use crate::settings::quota_caps::{percent_label, provider_key};
use crate::theme::Theme;
use chrono::{DateTime, Utc};
use gpui::{Div, SharedString, div, prelude::*};
use mast_engine::quota_settings::QuotaSettings;
use mast_proto::{AgentAccount, HarnessId};

/// One window tile.
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct WindowTile {
    pub label: String,
    pub used: String,
    pub note: String,
}

fn provider_name(harness: HarnessId) -> &'static str {
    crate::managed_accounts::harness_name(harness)
}

/// The active accounts' windows, in account order, with each provider's
/// hard cap (and the freeze cap once a window passes the hard cap).
pub(crate) fn window_tiles(
    accounts: &[AgentAccount],
    caps: Option<&QuotaSettings>,
    now: DateTime<Utc>,
) -> Vec<WindowTile> {
    accounts
        .iter()
        .filter(|a| a.active)
        .flat_map(|account| {
            let cap = caps.and_then(|caps| {
                provider_key(account.harness).map(|key| (caps.hard_cap_for(key), caps.freeze_cap))
            });
            account.usage_windows.iter().map(move |window| {
                let mut note: Vec<String> = Vec::new();
                if let Some(reset) = format_reset(window.resets_at, now) {
                    note.push(reset);
                }
                if let Some((hard, freeze)) = cap {
                    if window.used_fraction >= hard {
                        note.push(format!("freeze cap {}", percent_label(freeze)));
                    } else {
                        note.push(format!("hard cap {}", percent_label(hard)));
                    }
                }
                WindowTile {
                    label: format!("{} · {}", provider_name(account.harness), window.label),
                    used: percent_label(window.used_fraction.clamp(0.0, 1.0)),
                    note: note.join(" · "),
                }
            })
        })
        .collect()
}

/// How many tiles show and how many fold into the closing "+N" tile:
/// all of them when they fit, else one fewer than `limit` and the rest.
pub(crate) fn split_tiles(count: usize, limit: usize) -> (usize, usize) {
    if count <= limit {
        (count, 0)
    } else {
        let shown = limit.saturating_sub(1);
        (shown, count - shown)
    }
}

/// The strip itself; `None` before any active account reports a window.
pub(crate) fn render_window_strip(
    accounts: &[AgentAccount],
    caps: Option<&QuotaSettings>,
    theme: &Theme,
    now: DateTime<Utc>,
) -> Option<gpui::Stateful<Div>> {
    let tiles = window_tiles(accounts, caps, now);
    if tiles.is_empty() {
        return None;
    }
    let limit = if theme.ui_style.behavior.detail_columns {
        6
    } else {
        4
    };
    let (shown, hidden) = split_tiles(tiles.len(), limit);
    Some(
        table::kpi_row()
            .id("accounts-windows")
            .debug_selector(|| "accounts-windows".into())
            .mt(gpui::px(12.0))
            .children(tiles.into_iter().take(shown).map(|tile| {
                table::kpi_tile(
                    theme,
                    tile.label,
                    tile.used,
                    (!tile.note.is_empty()).then(|| SharedString::from(tile.note)),
                )
            }))
            .when(hidden > 0, |row| {
                row.child(
                    div()
                        .id("accounts-windows-more")
                        .debug_selector(|| "accounts-windows-more".into())
                        .child(table::kpi_tile(
                            theme,
                            "More windows",
                            format!("+{hidden}"),
                            Some("listed with each account below".into()),
                        )),
                )
            }),
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    fn account(harness: HarnessId, active: bool, windows: &[(&str, f32)]) -> AgentAccount {
        let mut account: AgentAccount = serde_json::from_value(serde_json::json!({
            "id": format!("{harness:?}"),
            "harness": harness,
            "active": active,
            "usageWindows": [],
        }))
        .unwrap();
        account.usage_windows = windows
            .iter()
            .map(|(label, used)| mast_proto::AgentUsageWindow {
                label: (*label).into(),
                used_fraction: *used,
                resets_at: None,
            })
            .collect();
        account
    }

    #[test]
    fn extra_windows_fold_into_a_plus_tile() {
        assert_eq!(split_tiles(3, 4), (3, 0));
        assert_eq!(split_tiles(4, 4), (4, 0));
        assert_eq!(split_tiles(6, 4), (3, 3), "four slots: three tiles and +3");
        assert_eq!(split_tiles(7, 6), (5, 2));
    }

    #[test]
    fn tiles_follow_active_accounts_and_name_the_cap_that_applies() {
        let accounts = vec![
            account(
                HarnessId::ClaudeCode,
                true,
                &[("5h", 0.62), ("weekly", 0.41)],
            ),
            account(HarnessId::ClaudeCode, false, &[("5h", 0.10)]),
            account(HarnessId::Antigravity, true, &[("daily", 0.9)]),
        ];
        let mut caps = QuotaSettings {
            hard_cap: 0.85,
            freeze_cap: 0.95,
            ..Default::default()
        };
        caps.provider_hard_caps.insert("antigravity".into(), 0.8);
        let tiles = window_tiles(&accounts, Some(&caps), Utc::now());
        assert_eq!(tiles.len(), 3, "the inactive account's window is left out");
        assert_eq!(tiles[0].used, "62%");
        assert_eq!(tiles[0].note, "hard cap 85%");
        assert_eq!(tiles[2].note, "freeze cap 95%");
        assert!(window_tiles(&accounts, None, Utc::now())[0].note.is_empty());
    }
}
