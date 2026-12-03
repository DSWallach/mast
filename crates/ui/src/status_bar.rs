//! The Compact status bar's model (R8): running, needs you, the active build,
//! branch and quota, one line along the window's bottom edge, in layouts whose
//! [`StyleBehavior::status_bar`](crate::ui_style::StyleBehavior) is set. It
//! replaces the sidebar footer: Settings and the account menu sit at its
//! right end. The mockup's usage pill and build chip have no in-window
//! counterpart in the app (usage is in the OS menu bar, builds in the running
//! popover), so the bar's quota and build items are their in-window home.

use crate::build_watch::jobs::{PanelModel, Tone};
use crate::menu_bar::UsageAccount;

/// What the shell knows when it builds the bar.
pub struct StatusBarInput<'a> {
    /// Chats with a live turn (the running popover's active count).
    pub running: usize,
    /// Open requests, native inputs and pending proposals (the Needs-you total).
    pub needs_you: usize,
    /// The device's build queue, when anything has ever queued.
    pub builds: Option<&'a PanelModel>,
    /// The selected chat's branch.
    pub branch: Option<&'a str>,
    /// The last usage probe, when one has answered.
    pub usage: Option<&'a [UsageAccount]>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BuildStatus {
    /// `nextest · building`, `clippy · queued #2`.
    pub label: String,
    /// Building (accent dot) or waiting (hollow ring).
    pub building: bool,
}

#[derive(Debug, Clone, PartialEq)]
pub struct QuotaStatus {
    /// The account's name, e.g. `Claude`.
    pub name: String,
    /// The fullest window, 0..=100.
    pub percent: u8,
    /// At or past the provider's hard cap (or 90% without one).
    pub warn: bool,
}

#[derive(Debug, Clone, PartialEq)]
pub struct StatusBar {
    pub running: usize,
    pub needs_you: usize,
    pub build: Option<BuildStatus>,
    pub branch: Option<String>,
    pub quota: Option<QuotaStatus>,
}

impl StatusBar {
    pub fn new(input: &StatusBarInput<'_>) -> Self {
        Self {
            running: input.running,
            needs_you: input.needs_you,
            build: input.builds.and_then(active_build),
            branch: input
                .branch
                .map(str::trim)
                .filter(|branch| !branch.is_empty())
                .map(str::to_owned),
            quota: input.usage.and_then(fullest_quota),
        }
    }

    /// `4 running`, `Nothing running`.
    pub fn running_label(&self) -> String {
        match self.running {
            0 => "Nothing running".to_owned(),
            n => format!("{n} running"),
        }
    }

    /// `3 needs you`; `None` when nothing waits, so the bar drops it.
    pub fn needs_you_label(&self) -> Option<String> {
        (self.needs_you > 0).then(|| format!("{} needs you", self.needs_you))
    }
}

/// The build to show: the first one building, else the first one waiting.
fn active_build(model: &PanelModel) -> Option<BuildStatus> {
    let row = model
        .active
        .iter()
        .find(|row| row.tone == Tone::Building)
        .or_else(|| model.active.iter().find(|row| row.tone == Tone::Waiting))?;
    let mut label = format!("{} \u{b7} {}", row.title, row.status);
    if model.quiet_window {
        label.push_str(" \u{b7} quiet window");
    }
    Some(BuildStatus {
        label,
        building: row.tone == Tone::Building,
    })
}

/// The Default-login account whose fullest window is fullest; managed
/// accounts only when there is no Default login with usage.
fn fullest_quota(accounts: &[UsageAccount]) -> Option<QuotaStatus> {
    let fullest = |default_login: bool| {
        accounts
            .iter()
            .filter(|account| account.default_login == default_login)
            .filter_map(|account| {
                let fraction = account
                    .windows
                    .iter()
                    .map(|window| window.fraction)
                    .fold(None, |max: Option<f32>, f| {
                        Some(max.map_or(f, |m| m.max(f)))
                    })?;
                Some((account, fraction))
            })
            .max_by(|a, b| a.1.total_cmp(&b.1))
    };
    let (account, fraction) = fullest(true).or_else(|| fullest(false))?;
    let fraction = fraction.clamp(0.0, 1.0);
    Some(QuotaStatus {
        name: account.name.clone(),
        percent: (fraction * 100.0).round() as u8,
        warn: fraction >= account.hard_cap.unwrap_or(0.9),
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::build_watch::jobs::PanelRow;
    use crate::menu_bar::UsageWindow;

    fn row(title: &str, status: &str, tone: Tone) -> PanelRow {
        PanelRow {
            job_id: title.to_owned(),
            chat_id: "chat".to_owned(),
            chat_title: None,
            title: title.to_owned(),
            status: status.to_owned(),
            tone,
            timing: String::new(),
            detail: None,
            can_cancel: false,
            in_flight: false,
        }
    }

    fn account(
        name: &str,
        default_login: bool,
        fractions: &[f32],
        cap: Option<f32>,
    ) -> UsageAccount {
        UsageAccount {
            name: name.to_owned(),
            windows: fractions
                .iter()
                .map(|&fraction| UsageWindow {
                    label: "5h".to_owned(),
                    fraction,
                    resets_at: None,
                })
                .collect(),
            note: None,
            hard_cap: cap,
            key: None,
            default_login,
            stale: None,
        }
    }

    fn input<'a>() -> StatusBarInput<'a> {
        StatusBarInput {
            running: 0,
            needs_you: 0,
            builds: None,
            branch: None,
            usage: None,
        }
    }

    #[test]
    fn an_idle_window_says_nothing_running_and_drops_the_rest() {
        let bar = StatusBar::new(&input());
        assert_eq!(bar.running_label(), "Nothing running");
        assert_eq!(bar.needs_you_label(), None);
        assert_eq!((bar.build, bar.branch, bar.quota), (None, None, None));
    }

    #[test]
    fn counts_branch_and_labels() {
        let bar = StatusBar::new(&StatusBarInput {
            running: 4,
            needs_you: 3,
            branch: Some(" work/ui-outline-mockups "),
            ..input()
        });
        assert_eq!(bar.running_label(), "4 running");
        assert_eq!(bar.needs_you_label().as_deref(), Some("3 needs you"));
        assert_eq!(bar.branch.as_deref(), Some("work/ui-outline-mockups"));
        let blank = StatusBar::new(&StatusBarInput {
            branch: Some("  "),
            ..input()
        });
        assert_eq!(blank.branch, None);
    }

    #[test]
    fn the_running_build_wins_over_a_queued_one() {
        let model = PanelModel {
            quiet_window: false,
            active: vec![
                row("clippy", "queued #2", Tone::Waiting),
                row("nextest", "building", Tone::Building),
            ],
            recent: vec![row("old", "passed", Tone::Good)],
        };
        let bar = StatusBar::new(&StatusBarInput {
            builds: Some(&model),
            ..input()
        });
        assert_eq!(
            bar.build,
            Some(BuildStatus {
                label: "nextest \u{b7} building".to_owned(),
                building: true
            })
        );
    }

    #[test]
    fn a_queued_build_shows_the_quiet_window_and_finished_ones_do_not_show() {
        let queued = PanelModel {
            quiet_window: true,
            active: vec![row("clippy", "queued #2", Tone::Waiting)],
            recent: vec![],
        };
        let bar = StatusBar::new(&StatusBarInput {
            builds: Some(&queued),
            ..input()
        });
        let build = bar.build.expect("queued build");
        assert_eq!(build.label, "clippy \u{b7} queued #2 \u{b7} quiet window");
        assert!(!build.building);
        let done = PanelModel {
            quiet_window: false,
            active: vec![],
            recent: vec![row("old", "passed", Tone::Good)],
        };
        let bar = StatusBar::new(&StatusBarInput {
            builds: Some(&done),
            ..input()
        });
        assert_eq!(bar.build, None);
    }

    #[test]
    fn quota_shows_the_fullest_default_login_window() {
        let accounts = [
            account("Codex", true, &[0.2, 0.41], None),
            account("Claude", true, &[0.62, 0.3], Some(0.7)),
            account("Team", false, &[0.99], None),
            account("Signed out", true, &[], None),
        ];
        let bar = StatusBar::new(&StatusBarInput {
            usage: Some(&accounts),
            ..input()
        });
        assert_eq!(
            bar.quota,
            Some(QuotaStatus {
                name: "Claude".to_owned(),
                percent: 62,
                warn: false
            })
        );
    }

    #[test]
    fn quota_warns_at_the_hard_cap_and_falls_back_to_managed_accounts() {
        let capped = [account("Claude", true, &[0.72], Some(0.7))];
        let bar = StatusBar::new(&StatusBarInput {
            usage: Some(&capped),
            ..input()
        });
        assert!(bar.quota.expect("quota").warn);
        let managed = [account("Team", false, &[0.95], None)];
        let bar = StatusBar::new(&StatusBarInput {
            usage: Some(&managed),
            ..input()
        });
        assert_eq!(
            bar.quota,
            Some(QuotaStatus {
                name: "Team".to_owned(),
                percent: 95,
                warn: true
            })
        );
    }
}
