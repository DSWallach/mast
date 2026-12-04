use super::*;
use chrono::TimeZone;
use mast_proto::{AgentAccount, AgentUsageWindow, InterruptedOutcome, InterruptedRun, ManagedAccount};

use crate::running_chats::{self, Input, RunState, Toggled};

fn now() -> DateTime<Utc> {
    // A Friday.
    Utc.with_ymd_and_hms(2026, 10, 30, 12, 0, 0).unwrap()
}

fn input(id: &str, state: RunState, mins_ago: i64, account: Option<&str>) -> Input {
    Input {
        chat_id: id.into(),
        parent_id: None,
        space_id: Some("m".into()),
        title: format!("chat {id}"),
        state,
        since: Some(now() - chrono::Duration::minutes(mins_ago)),
        activity: String::new(),
        item_path: None,
        account: account.map(str::to_owned),
        model: None,
        background: 0,
        admin: false,
    }
}

fn snapshot(inputs: &[Input]) -> Snapshot {
    running_chats::snapshot(inputs, &[("m".into(), "Mast".into())], &Toggled::new(), now())
}

fn window(label: &str, fraction: f32, resets_in_mins: i64) -> mast_proto::AgentUsageWindow {
    AgentUsageWindow {
        label: label.into(),
        used_fraction: fraction,
        resets_at: Some(now() + chrono::Duration::minutes(resets_in_mins)),
    }
}

fn menu(snapshot: &Snapshot, usage: Option<&[UsageAccount]>, pending: Option<PendingBuild>) -> MenuView {
    build_menu(
        &MenuInput {
            snapshot,
            interrupted: None,
            usage: usage.map_or(UsageView::Loading, UsageView::Accounts),
            pending,
            light: AppLight::Input,
            now: now(),
        },
        &Utc,
    )
}

fn texts(view: &MenuView) -> Vec<String> {
    view.items
        .iter()
        .map(|item| match item {
            Item::Title(text) | Item::Section(text) => text.clone(),
            Item::Chat { text, .. } | Item::Line { text, .. } => text.text.clone(),
            Item::Action { label, .. } => label.clone(),
            Item::Separator => "---".into(),
        })
        .collect()
}

// --- reset countdowns -------------------------------------------------------

#[test]
fn resets_within_a_day_count_down() {
    let at = |mins: i64| Some(now() + chrono::Duration::minutes(mins));
    assert_eq!(format_reset(at(72), now(), &Utc), "resets in 1h 12m");
    assert_eq!(format_reset(at(38), now(), &Utc), "resets in 38m");
    assert_eq!(format_reset(at(120), now(), &Utc), "resets in 2h");
    assert_eq!(format_reset(at(23 * 60 + 59), now(), &Utc), "resets in 23h 59m");
    assert_eq!(
        format_reset(Some(now() + chrono::Duration::seconds(20)), now(), &Utc),
        "resets in <1m"
    );
}

#[test]
fn resets_beyond_a_day_name_the_weekday_and_time() {
    // Friday 12:00 + 6 days = Thursday 12:00 the week after... use a fixed target.
    let thursday = Utc.with_ymd_and_hms(2026, 11, 5, 9, 0, 0).unwrap();
    assert_eq!(format_reset(Some(thursday), now(), &Utc), "resets Thu 9:00");
    let exactly_a_day = now() + chrono::Duration::hours(24);
    assert_eq!(format_reset(Some(exactly_a_day), now(), &Utc), "resets Sat 12:00");
}

#[test]
fn a_reset_in_the_past_is_resetting_and_no_reset_is_blank() {
    assert_eq!(
        format_reset(Some(now() - chrono::Duration::minutes(1)), now(), &Utc),
        "resetting"
    );
    assert_eq!(format_reset(None, now(), &Utc), "");
}

#[test]
fn reset_weekday_follows_the_given_time_zone() {
    let late = Utc.with_ymd_and_hms(2026, 11, 5, 23, 30, 0).unwrap();
    let plus_two = chrono::FixedOffset::east_opt(2 * 3600).unwrap();
    assert_eq!(format_reset(Some(late), now(), &Utc), "resets Thu 23:30");
    assert_eq!(format_reset(Some(late), now(), &plus_two), "resets Fri 1:30");
}

// --- bars and percentages ----------------------------------------------------

#[test]
fn bars_fill_by_tenths_and_clamp() {
    assert_eq!(bar_cells(0.0), (0, 10));
    assert_eq!(bar_cells(0.62), (6, 4));
    assert_eq!(bar_cells(1.0), (10, 0));
    assert_eq!(bar_cells(7.0), (10, 0));
    assert_eq!(bar_cells(-1.0), (0, 10));
    assert_eq!(percent(0.915), 92);
    assert_eq!(percent(2.0), 100);
}

// --- near-limit rule ----------------------------------------------------------

fn account(name: &str, session: f32, week: f32) -> UsageAccount {
    UsageAccount {
        note: None,
        hard_cap: None,
        key: None,
        default_login: true,
        stale: None,
        name: name.into(),
        windows: vec![
            UsageWindow {
                label: "5h".into(),
                fraction: session,
                resets_at: Some(now() + chrono::Duration::minutes(38)),
            },
            UsageWindow {
                label: "wk".into(),
                fraction: week,
                resets_at: None,
            },
        ],
    }
}

#[test]
fn near_limit_starts_at_eighty_percent_on_either_window() {
    assert!(!account("a", 0.79, 0.10).near_limit());
    assert!(account("a", 0.80, 0.10).near_limit());
    assert!(account("a", 0.10, 0.85).near_limit(), "the weekly window counts");
    assert_eq!(account("a", 0.94, 0.1).level(), UsageLevel::Warn);
    assert_eq!(account("a", 0.1, 0.95).level(), UsageLevel::Critical);
    assert!(!UsageAccount { name: "x".into(), windows: vec![], note: None, hard_cap: None, key: None, default_login: true, stale: None }.near_limit());
}

#[test]
fn a_near_limit_account_is_flagged_and_toned_in_the_menu() {
    let usage = [account("Default \u{b7} Claude Code", 0.62, 0.41), account("Personal \u{b7} Claude Code", 0.91, 0.73)];
    let view = menu(&snapshot(&[]), Some(&usage), None);
    let lines = texts(&view);
    assert!(!lines.iter().any(|l| l.starts_with("Default") && l.contains("near limit")));
    assert!(lines.iter().any(|l| l.starts_with("Personal") && l.contains("\u{26a0} near limit")));
    let personal_5h = view
        .items
        .iter()
        .find_map(|item| match item {
            Item::Line { text, .. } if text.text.contains("91%") => Some(text),
            _ => None,
        })
        .expect("the 91% line");
    assert!(personal_5h.text.contains("5h  ██████████   91%"), "{}", personal_5h.text);
    // Nine filled cells in the tone, one track cell, and the percentage in the label colour.
    assert!(personal_5h.spans.iter().any(|s| s.tone == Tone::Bromine && s.len == 9));
    assert!(personal_5h.spans.iter().any(|s| s.tone == Tone::Track && s.len == 1));
    assert!(!personal_5h.spans.iter().any(|s| s.start >= 4 + 10 && s.start < 4 + 10 + 6 && s.tone != Tone::Muted), "the % is not tinted");
    assert!(personal_5h.text.ends_with("resets in 38m"));
    assert!(personal_5h.spans.iter().any(|s| s.tone == Tone::Bromine));
    let critical = [account("x", 0.97, 0.1)];
    let view = menu(&snapshot(&[]), Some(&critical), None);
    assert!(view.items.iter().any(|item| matches!(item,
        Item::Line { text, .. } if text.spans.iter().any(|s| s.tone == Tone::Cadmium))));
}

#[test]
fn the_hard_cap_is_marked_on_each_usage_bar() {
    assert_eq!(cap_cell(0.85), 8);
    assert_eq!(cap_cell(0.50), 5);
    assert_eq!(cap_cell(1.0), 9);
    assert_eq!(cap_cell(0.0), 0);

    let mut under = account("Default \u{b7} Claude Code", 0.62, 0.41);
    under.hard_cap = Some(0.85);
    let view = menu(&snapshot(&[]), Some(&[under]), None);
    let line = view
        .items
        .iter()
        .find_map(|item| match item {
            Item::Line { text, .. } if text.text.contains("62%") => Some(text),
            _ => None,
        })
        .expect("the 62% line");
    // Six filled cells, two empty, the tick, one empty; then the cap in words.
    assert!(line.text.contains("5h  \u{2588}\u{2588}\u{2588}\u{2588}\u{2588}\u{2588}\u{2588}\u{2588}\u{2503}\u{2588}   62%  cap 85%"), "{}", line.text);
    assert!(line.spans.iter().any(|s| s.tone == Tone::Muted && s.len == 1), "the tick is quiet below the cap");

    let mut over = account("Default \u{b7} Claude Code", 0.91, 0.41);
    over.hard_cap = Some(0.85);
    let view = menu(&snapshot(&[]), Some(&[over]), None);
    let line = view
        .items
        .iter()
        .find_map(|item| match item {
            Item::Line { text, .. } if text.text.contains("91%") => Some(text),
            _ => None,
        })
        .expect("the 91% line");
    assert!(line.spans.iter().any(|s| s.tone == Tone::Cadmium && s.len == 1), "the tick is red past the cap");

    // Without a cap the bar is unchanged.
    let plain = menu(&snapshot(&[]), Some(&[account("x", 0.62, 0.41)]), None);
    assert!(texts(&plain).iter().all(|l| !l.contains('\u{2503}') && !l.contains("cap ")));
}

#[test]
fn usage_accounts_carry_the_cap_of_their_provider() {
    let global = AgentAccountsSnapshot {
        accounts: vec![
            slot("c", HarnessId::ClaudeCode, true, vec![window("Session", 0.5, 30)]),
            slot("x", HarnessId::Codex, true, vec![window("Session", 0.5, 30)]),
        ],
        warnings: vec![],
    };
    let caps = |harness| (harness == HarnessId::Codex).then_some(0.7);
    let accounts = usage_accounts_with_caps(Some(&global), None, &caps);
    assert_eq!(
        accounts.iter().map(|a| a.hard_cap).collect::<Vec<_>>(),
        [None, Some(0.7)]
    );
    assert!(usage_accounts(Some(&global), None).iter().all(|a| a.hard_cap.is_none()));
}

// --- usage accounts -----------------------------------------------------------

fn slot(id: &str, harness: HarnessId, active: bool, windows: Vec<AgentUsageWindow>) -> AgentAccount {
    AgentAccount {
        id: id.into(),
        harness,
        email: None,
        plan_label: None,
        active,
        usage_windows: windows,
        display_name: None,
        organization: None,
        auth_kind: None,
        switchable: true,
        saved_at: None,
        promoted: false,
    }
}

fn managed(label: &str, harness: HarnessId, signed_in: bool) -> ManagedAccount {
    ManagedAccount {
        id: label.into(),
        harness,
        label: label.into(),
        email: None,
        signed_in,
        plan_label: None,
        usage_windows: vec![window("Session", 0.2, 30), window("Week", 0.5, 3000)],
        usage_note: None,
    }
}

#[test]
fn usage_accounts_list_default_then_managed_per_harness_and_skip_unused_saved_logins() {
    let global = AgentAccountsSnapshot {
        accounts: vec![
            slot("saved", HarnessId::ClaudeCode, false, vec![window("Session", 0.9, 5)]),
            slot("live", HarnessId::ClaudeCode, true, vec![window("Session", 0.62, 72), window("Week", 0.41, 3000)]),
            slot("cx", HarnessId::Codex, true, vec![window("Session", 0.18, 220), window("Month", 0.5, 9000)]),
            slot("cursor", HarnessId::Cursor, true, vec![window("Session", 0.5, 5)]),
        ],
        warnings: vec![],
    };
    let managed = ManagedAccountsSnapshot {
        accounts: vec![
            managed("Personal", HarnessId::ClaudeCode, true),
            managed("Signed out", HarnessId::ClaudeCode, false),
            managed("Work", HarnessId::Codex, true),
        ],
        ..Default::default()
    };
    let accounts = usage_accounts(Some(&global), Some(&managed));
    let names: Vec<&str> = accounts.iter().map(|a| a.name.as_str()).collect();
    assert_eq!(
        names,
        [
            "Default \u{b7} Claude Code",
            "Personal \u{b7} Claude Code",
            "Signed out \u{b7} Claude Code",
            "Default \u{b7} Codex",
            "Work \u{b7} Codex"
        ]
    );
    let labels: Vec<&str> = accounts[0].windows.iter().map(|w| w.label.as_str()).collect();
    assert_eq!(labels, ["5h", "wk"]);
    assert_eq!(accounts[3].windows[1].label, "mo");
    assert!(usage_accounts(None, None).is_empty());
}

#[test]
fn usage_accounts_includes_antigravity_with_meters() {
    let global = AgentAccountsSnapshot {
        accounts: vec![
            slot("agy", HarnessId::Antigravity, true, vec![window("Session", 0.42, 100), window("Week", 0.81, 2000)]),
        ],
        warnings: vec![],
    };
    let accounts = usage_accounts(Some(&global), None);
    assert_eq!(accounts.len(), 1);
    assert_eq!(accounts[0].name, "Default \u{b7} Antigravity");
    let labels: Vec<&str> = accounts[0].windows.iter().map(|w| w.label.as_str()).collect();
    assert_eq!(labels, ["5h", "wk"]);
    assert!((accounts[0].windows[0].fraction - 0.42).abs() < 1e-5);
    assert!((accounts[0].windows[1].fraction - 0.81).abs() < 1e-5);
}

// --- menu sections and order ----------------------------------------------------

#[test]
fn the_menu_lists_needs_you_before_running_then_usage_then_the_footer() {
    let snap = snapshot(&[
        input("a", RunState::Working, 24, Some("Default")),
        input("b", RunState::Awaiting, 2, None),
        input("c", RunState::Working, 6, None),
        input("d", RunState::Errored, 11, None),
        input("e", RunState::Working, 63, Some("Personal")),
    ]);
    let usage = [account("Default \u{b7} Claude Code", 0.62, 0.41)];
    let pending = PendingBuild { changes: Some(4), armed: false };
    let view = menu(&snap, Some(&usage), Some(pending));
    let lines = texts(&view);
    assert_eq!(lines[0], "5 running \u{b7} 2 need you");
    let at = |needle: &str| lines.iter().position(|l| l.contains(needle)).unwrap_or_else(|| panic!("{needle}: {lines:?}"));
    assert_eq!(lines[1], "Needs you \u{b7} 2");
    assert!(at("chat b") < at("chat d") || at("chat d") < at("Running"));
    assert!(at("Needs you") < at("Running \u{b7} 3"));
    assert!(at("chat d") < at("Running \u{b7} 3"), "errored chats are in Needs you");
    assert!(at("Running \u{b7} 3") < at("chat a"));
    assert!(at("chat e") < at("Usage"));
    assert!(at("Usage") < at("Restart when idle"));
    assert!(at("Restart when idle") < at("Open Mast"));
    assert_eq!(lines.last().unwrap(), "Quit Mast");
    assert!(lines.iter().any(|l| l == "Restart when idle  \u{b7}  4 changes"));
    // A running row names its account and elapsed time; a needs-you row says why.
    assert!(lines[at("chat a")].ends_with("Default \u{b7} 24m"));
    assert!(lines[at("chat b")].ends_with("needs you 2m"));
    assert!(lines[at("chat d")].ends_with("errored 11m"));
}

#[test]
fn clicking_a_chat_row_opens_that_chat() {
    let snap = snapshot(&[input("b", RunState::Awaiting, 2, None)]);
    let view = menu(&snap, None, None);
    assert!(view.items.iter().any(|item| matches!(item,
        Item::Chat { chat_id, .. } if chat_id == "b")));
}

#[test]
fn restart_shows_only_with_a_pending_build_and_once_armed_is_a_status_line() {
    let snap = snapshot(&[input("a", RunState::Working, 1, None)]);
    assert!(!texts(&menu(&snap, None, None)).iter().any(|l| l.contains("Restart")));
    let armed = menu(&snap, None, Some(PendingBuild { changes: None, armed: true }));
    assert!(texts(&armed).iter().any(|l| l == "Restarting when idle\u{2026}"));
    assert!(!armed.items.iter().any(|item| matches!(item,
        Item::Action { action: MenuAction::RestartWhenIdle, .. })));
    let unarmed = menu(&snap, None, Some(PendingBuild { changes: None, armed: false }));
    assert!(texts(&unarmed).iter().any(|l| l == "Restart when idle  \u{b7}  new build"));
}

#[test]
fn nothing_running_has_the_footer_only() {
    let view = menu(&snapshot(&[]), Some(&[]), None);
    assert_eq!(
        texts(&view),
        ["Nothing running", "---", "Usage", "no accounts signed in", "---", "Open Mast", "Quit Mast"]
    );
}

#[test]
fn usage_loads_then_unavailable_accounts_say_so() {
    let loading = texts(&menu(&snapshot(&[]), None, None));
    assert!(loading.iter().any(|l| l == "Usage") && loading.iter().any(|l| l == "Loading\u{2026}"));
    let empty = [UsageAccount { name: "Default \u{b7} Codex".into(), windows: vec![], note: None, hard_cap: None, key: None, default_login: true, stale: None }];
    let lines = texts(&menu(&snapshot(&[]), Some(&empty), None));
    assert!(lines.iter().any(|l| l == "usage unavailable \u{2014} no usage data"));
}

#[test]
fn long_lists_cap_and_point_to_mast() {
    let inputs: Vec<Input> = (0..12)
        .map(|i| input(&format!("w{i:02}"), RunState::Working, i + 1, None))
        .collect();
    let view = menu(&snapshot(&inputs), None, None);
    let chats = view.items.iter().filter(|i| matches!(i, Item::Chat { .. })).count();
    assert_eq!(chats, MAX_CHAT_ROWS);
    assert!(texts(&view).iter().any(|l| l == "4 more in Mast\u{2026}"));
}

#[test]
fn titles_are_truncated_with_an_ellipsis() {
    assert_eq!(truncate_title("short"), "short");
    let long = "x".repeat(80);
    let cut = truncate_title(&long);
    assert_eq!(cut.chars().count(), MAX_TITLE_CHARS);
    assert!(cut.ends_with('\u{2026}'));
}

// --- interrupted -------------------------------------------------------------------

#[test]
fn the_interrupted_block_offers_resume_all_for_chats_needing_a_decision() {
    let runs = [
        InterruptedRun { chat_id: "r".into(), interrupted_at_ms: now().timestamp_millis(), outcome: InterruptedOutcome::Resumed },
        InterruptedRun { chat_id: "s".into(), interrupted_at_ms: now().timestamp_millis(), outcome: InterruptedOutcome::Exhausted },
        InterruptedRun { chat_id: "t".into(), interrupted_at_ms: now().timestamp_millis(), outcome: InterruptedOutcome::Stale },
    ];
    let block = running_chats::interrupted_block(&runs, |id| Some(format!("chat {id}"))).unwrap();
    let snap = snapshot(&[]);
    let view = build_menu(
        &MenuInput {
            snapshot: &snap,
            interrupted: Some(&block),
            usage: UsageView::Accounts(&[]),
            pending: None,
            light: AppLight::Idle,
            now: now(),
        },
        &Utc,
    );
    let lines = texts(&view);
    assert!(lines.iter().any(|l| l == "Interrupted by the restart at 12:00 \u{b7} 3"));
    assert!(lines.iter().any(|l| l == "1 resumed automatically"));
    assert!(lines.iter().any(|l| l == "Resume all (2)"));
    let resume = view.items.iter().find_map(|item| match item {
        Item::Action { action: MenuAction::ResumeAll(ids), .. } => Some(ids.clone()),
        _ => None,
    });
    assert_eq!(resume, Some(vec!["s".to_owned(), "t".to_owned()]));
}

// --- glyph ----------------------------------------------------------------------------

fn pixel(rgba: &[u8], width: u32, x: u32, y: u32) -> [u8; 4] {
    let at = ((y * width + x) * 4) as usize;
    [rgba[at], rgba[at + 1], rgba[at + 2], rgba[at + 3]]
}

#[test]
fn the_glyph_is_the_lamp_colour_in_the_middle_and_clear_in_the_corners() {
    for light in AppLight::ALL {
        let rgba = lamp_rgba(Glyph { light, ring: false, bars: GlyphBars::default() });
        assert_eq!(rgba.len(), (GLYPH_PX * GLYPH_PX * 4) as usize);
        let [r, g, b, a] = pixel(&rgba, GLYPH_PX, GLYPH_PX / 2, GLYPH_PX / 2);
        assert_eq!([r, g, b], lamp_color(light), "{light:?}");
        assert_eq!(a, 255);
        assert_eq!(pixel(&rgba, GLYPH_PX, 0, 0)[3], 0, "{light:?} corner is clear");
    }
}

#[test]
fn every_state_has_its_own_colour() {
    let colours: Vec<[u8; 3]> = AppLight::ALL.iter().map(|l| lamp_color(*l)).collect();
    for (i, a) in colours.iter().enumerate() {
        for b in &colours[i + 1..] {
            assert_ne!(a, b);
        }
    }
}

#[test]
fn a_pending_build_adds_a_ring_and_nothing_else_changes_inside() {
    let plain = lamp_rgba(Glyph { light: AppLight::Working, ring: false, bars: GlyphBars::default() });
    let ringed = lamp_rgba(Glyph { light: AppLight::Working, ring: true, bars: GlyphBars::default() });
    // On the ring's radius (x = centre + 18).
    let on_ring = (GLYPH_PX / 2 + 18, GLYPH_PX / 2);
    assert_eq!(pixel(&plain, GLYPH_PX, on_ring.0, on_ring.1)[3], 0);
    assert_eq!(pixel(&ringed, GLYPH_PX, on_ring.0, on_ring.1), [RING_COLOR[0], RING_COLOR[1], RING_COLOR[2], 255]);
    assert_eq!(pixel(&plain, GLYPH_PX, GLYPH_PX / 2, GLYPH_PX / 2), pixel(&ringed, GLYPH_PX, GLYPH_PX / 2, GLYPH_PX / 2));
}

#[test]
fn the_glyph_follows_the_light_and_the_pending_build() {
    let snap = snapshot(&[]);
    let view = build_menu(
        &MenuInput { snapshot: &snap, interrupted: None, usage: UsageView::Accounts(&[]), pending: Some(PendingBuild { changes: None, armed: false }), light: AppLight::Error, now: now() },
        &Utc,
    );
    assert_eq!(view.glyph, Glyph { light: AppLight::Error, ring: true, bars: GlyphBars::default() });
    assert!(view.tooltip.contains("new build installed"));
    let view = menu(&snap, Some(&[]), None);
    assert_eq!(view.glyph, Glyph { light: AppLight::Input, ring: false, bars: GlyphBars::default() });
}

#[test]
fn the_glyph_encodes_as_a_png_at_144_dpi() {
    let png = glyph_png(Glyph { light: AppLight::Idle, ring: true, bars: GlyphBars::default() });
    assert_eq!(&png[..8], b"\x89PNG\r\n\x1a\n");
    assert!(png.windows(4).any(|w| w == b"pHYs"));
}

// --- mini bars in the glyph -----------------------------------------------------

fn bars_glyph(bars: GlyphBars) -> Glyph {
    Glyph { light: AppLight::Working, ring: false, bars }
}

#[test]
fn one_mini_bar_per_account_with_a_session_window_up_to_four() {
    let usage = [
        account("a", 0.62, 0.4),
        UsageAccount { name: "no windows".into(), windows: vec![], note: None, hard_cap: None, key: None, default_login: true, stale: None },
        account("b", 0.91, 0.7),
        account("c", 0.18, 0.5),
    ];
    let bars = GlyphBars::from_usage(Some(&usage), now());
    assert_eq!((bars.len, &bars.percent[..3]), (3, &[62, 91, 18][..]));
    assert_eq!(GlyphBars::from_usage(None, now()).len, 0, "nothing while usage loads");
    let many: Vec<UsageAccount> = (0..7).map(|i| account("x", i as f32 / 10.0, 0.0)).collect();
    assert_eq!(GlyphBars::from_usage(Some(&many), now()).len as usize, MAX_GLYPH_BARS);
}

#[test]
fn the_glyph_widens_by_the_bars_and_stays_square_without_them() {
    assert_eq!(glyph_width(bars_glyph(GlyphBars::default())), GLYPH_PX);
    let three = GlyphBars { percent: [62, 91, 18, 0], len: 3 };
    assert_eq!(glyph_width(bars_glyph(three)), GLYPH_PX + 4 + 3 * 6 + 2 * 3);
    let glyph = bars_glyph(three);
    assert_eq!(lamp_rgba(glyph).len() as u32, glyph_width(glyph) * GLYPH_PX * 4);
}

#[test]
fn a_mini_bar_is_filled_by_its_percent_and_coloured_by_level() {
    let bars = GlyphBars { percent: [50, 91, 97, 0], len: 3 };
    let glyph = bars_glyph(bars);
    let (width, rgba) = (glyph_width(glyph), lamp_rgba(glyph));
    let base = (GLYPH_PX + BAR_H) / 2;
    let column = |i: u32| GLYPH_PX + BAR_LEAD + i * (BAR_W + BAR_GAP) + BAR_W / 2;
    let filled_rows = |i: u32| {
        (0..BAR_H)
            .filter(|dy| pixel(&rgba, width, column(i), base - 1 - dy)[3] == 255)
            .count() as u32
    };
    assert_eq!(filled_rows(0), BAR_H / 2);
    assert!(filled_rows(1) > filled_rows(0) && filled_rows(2) > filled_rows(1));
    let top = |i: u32| pixel(&rgba, width, column(i), base - 1);
    assert_eq!(&top(0)[..3], &bar_color(50));
    assert_eq!(&top(1)[..3], &[0xDF, 0xBE, 0x1B], "91% is bromine");
    assert_eq!(&top(2)[..3], &[0xFE, 0x4B, 0x25], "97% is cadmium");
    // Above the fill the track shows, faintly; outside the bars it is clear.
    assert_eq!(pixel(&rgba, width, column(0), base - BAR_H)[3], TRACK_ALPHA);
    assert_eq!(pixel(&rgba, width, GLYPH_PX + 1, GLYPH_PX / 2)[3], 0);
}

#[test]
fn an_empty_account_still_shows_a_stub_and_the_menu_glyph_carries_the_bars() {
    let zero = GlyphBars { percent: [0, 0, 0, 0], len: 1 };
    let glyph = bars_glyph(zero);
    let (width, rgba) = (glyph_width(glyph), lamp_rgba(glyph));
    let x = GLYPH_PX + BAR_LEAD + BAR_W / 2;
    let base = (GLYPH_PX + BAR_H) / 2;
    assert_eq!(pixel(&rgba, width, x, base - 1)[3], 255);
    let usage = [account("a", 0.62, 0.4), account("b", 0.91, 0.7)];
    let view = menu(&snapshot(&[]), Some(&usage), None);
    assert_eq!(view.glyph.bars.len, 2);
    assert!(view.tooltip.contains("a 5h 62%") && view.tooltip.contains("b 5h 91%"));
}

// --- unavailable usage ------------------------------------------------------------

fn managed_with(label: &str, harness: HarnessId, signed_in: bool, note: Option<&str>) -> ManagedAccount {
    ManagedAccount {
        id: label.into(),
        harness,
        label: label.into(),
        email: None,
        signed_in,
        plan_label: None,
        usage_windows: vec![],
        usage_note: note.map(str::to_owned),
    }
}

#[test]
fn an_account_without_windows_says_why_in_its_card() {
    let global = AgentAccountsSnapshot {
        accounts: vec![{
            let mut key = slot("live", HarnessId::Codex, true, vec![]);
            key.auth_kind = Some(mast_proto::AgentAuthKind::ApiKey);
            key
        }],
        warnings: vec![],
    };
    let managed = ManagedAccountsSnapshot {
        accounts: vec![
            managed_with("me@x.com", HarnessId::ClaudeCode, true, Some("token expired \u{2014} start a chat on this account to refresh it")),
            managed_with("old@x.com", HarnessId::ClaudeCode, false, None),
            managed_with("bare@x.com", HarnessId::Codex, true, None),
        ],
        ..Default::default()
    };
    let accounts = usage_accounts(Some(&global), Some(&managed));
    let view = menu(&snapshot(&[]), Some(&accounts), None);
    let lines = texts(&view);
    for want in [
        "usage unavailable \u{2014} token expired \u{2014} start a chat on this account to refresh it",
        "usage unavailable \u{2014} not signed in",
        "usage unavailable \u{2014} no usage data",
        "usage unavailable \u{2014} API key, no plan usage",
    ] {
        assert!(lines.iter().any(|l| l == want), "{want}: {lines:?}");
    }
    // Each reason sits under its account's name.
    let at = |needle: &str| lines.iter().position(|l| l.starts_with(needle)).unwrap();
    assert_eq!(lines[at("me@x.com") + 1], "usage unavailable \u{2014} token expired \u{2014} start a chat on this account to refresh it");
}

#[test]
fn a_failed_probe_with_nothing_cached_shows_the_reason_and_loading_is_distinct() {
    let snap = snapshot(&[]);
    let view = build_menu(
        &MenuInput { snapshot: &snap, interrupted: None, usage: UsageView::Failed(StaleReason::RefreshFailed), pending: None, light: AppLight::Idle, now: now() },
        &Utc,
    );
    assert!(texts(&view).iter().any(|l| l == "usage unavailable \u{2014} refresh failed"));
    assert_eq!(view.glyph.bars.len, 0, "no bars without data");
    assert!(texts(&menu(&snap, None, None)).iter().any(|l| l == "Loading\u{2026}"));
}

// --- refresh schedule (fake clock) -----------------------------------------------

#[test]
fn startup_probes_once_then_waits_for_the_period() {
    let t0 = std::time::Instant::now();
    let at = |secs: u64| t0 + std::time::Duration::from_secs(secs);
    let mut schedule = UsageSchedule::default();
    assert!(schedule.due(at(0), UsageTrigger::Tick), "the startup probe is due at once");
    schedule.begin();
    assert!(!schedule.due(at(1), UsageTrigger::Tick), "not while one is in flight");
    assert!(!schedule.due(at(1), UsageTrigger::MenuOpen));
    schedule.finish(at(2), true);
    assert!(!schedule.due(at(3), UsageTrigger::Tick));
    assert!(!schedule.due(at(2 + USAGE_PERIODIC_SECS - 1), UsageTrigger::Tick));
    assert!(schedule.due(at(2 + USAGE_PERIODIC_SECS), UsageTrigger::Tick), "every five minutes");
}

#[test]
fn opening_the_menu_refreshes_only_a_stale_probe() {
    let t0 = std::time::Instant::now();
    let at = |secs: u64| t0 + std::time::Duration::from_secs(secs);
    let mut schedule = UsageSchedule::default();
    schedule.begin();
    schedule.finish(at(0), true);
    assert!(!schedule.due(at(USAGE_STALE_SECS - 1), UsageTrigger::MenuOpen), "the 60 s cache");
    assert!(schedule.due(at(USAGE_STALE_SECS), UsageTrigger::MenuOpen));
    assert!(!schedule.due(at(USAGE_STALE_SECS), UsageTrigger::Tick), "a tick still waits for the period");
}

#[test]
fn a_failed_probe_is_retried_after_a_minute_not_five() {
    let t0 = std::time::Instant::now();
    let at = |secs: u64| t0 + std::time::Duration::from_secs(secs);
    let mut schedule = UsageSchedule::default();
    schedule.begin();
    schedule.finish(at(0), false);
    assert!(!schedule.due(at(USAGE_STALE_SECS - 1), UsageTrigger::Tick));
    assert!(schedule.due(at(USAGE_STALE_SECS), UsageTrigger::Tick));
    schedule.begin();
    schedule.finish(at(USAGE_STALE_SECS), true);
    assert!(!schedule.due(at(2 * USAGE_STALE_SECS), UsageTrigger::Tick), "success goes back to five minutes");
}

// --- admin chats ------------------------------------------------------------

#[test]
fn an_admin_chat_row_carries_an_admin_tag_and_others_do_not() {
    let mut admin = input("a", RunState::Working, 3, None);
    admin.admin = true;
    let plain = input("b", RunState::Working, 4, None);
    let snap = snapshot(&[admin, plain]);
    let rows = texts(&menu(&snap, None, None));
    let admin_row = rows.iter().find(|t| t.contains("chat a")).unwrap();
    let plain_row = rows.iter().find(|t| t.contains("chat b")).unwrap();
    assert!(admin_row.contains("\u{b7} Admin"), "{admin_row}");
    assert!(!plain_row.contains("Admin"), "{plain_row}");
}

#[test]
fn requests_are_ordered_by_priority_then_age() {
    use crate::work_outline::required_actions::NeedsGroup;
    use mast_proto::work_outline_user_actions::UserActionKind;
    let mut view = menu(&snapshot(&[]), None, None);
    let request = |id: &str, group, created_at| RequestPreview {
        space_id: "space".into(), request_id: id.into(), group,
        kind: UserActionKind::Ask, text: id.into(), origin: "Chat / Item".into(), created_at, actions: Vec::new(),
    };
    insert_requests(&mut view, vec![
        request("normal", NeedsGroup::ReadyToMerge, 1),
        request("later", NeedsGroup::Blocking, 3),
        request("earlier", NeedsGroup::Blocking, 2),
    ], Vec::new(), now());
    let ids: Vec<&str> = view.items.iter().filter_map(|item| match item {
        Item::Action { action: MenuAction::OpenRequest { request_id, .. }, .. } => Some(request_id.as_str()),
        _ => None,
    }).collect();
    assert_eq!(ids, ["earlier", "later", "normal"]);
    assert!(matches!(view.items.iter().find(|item| matches!(item,
        Item::Action { action: MenuAction::DismissAllRequests(_), .. })),
        Some(Item::Action { action: MenuAction::DismissAllRequests(ids), label })
            if ids == &["earlier", "later", "normal"] && label == "Dismiss all"));
}

#[test]
fn mixed_requests_and_proposals_count_both_but_dismiss_only_requests() {
    use crate::work_outline::required_actions::NeedsGroup;
    use mast_proto::work_outline_user_actions::UserActionKind;

    let mut view = menu(&snapshot(&[]), None, None);
    insert_requests(
        &mut view,
        vec![RequestPreview {
            space_id: "space-a".into(),
            request_id: "req-1".into(),
            group: NeedsGroup::Blocking,
            kind: UserActionKind::Ask,
            text: "Confirm the release scope".into(),
            origin: "Chat / Release".into(),
            created_at: 2,
            actions: Vec::new(),
        }],
        vec![ProposalPreview {
            space_id: "space-b".into(),
            item_id: "release".into(),
            text: "Keep the build log".into(),
            origin: "Release".into(),
            created_at: 1,
        }],
        now(),
    );

    assert_eq!(view.items[1], Item::Section("Requests · 2".into()));
    assert!(matches!(
        &view.items[2],
        Item::Action { action: MenuAction::OpenRequest { request_id, .. }, .. }
            if request_id == "req-1"
    ));
    assert!(matches!(
        &view.items[3],
        Item::Action { action: MenuAction::OpenInstructionProposals { item_id, .. }, .. }
            if item_id == "release"
    ));
    assert_eq!(
        view.items[4],
        Item::Action {
            action: MenuAction::DismissAllRequests(vec!["req-1".into()]),
            label: "Dismiss all requests".into(),
        }
    );
}

#[test]
fn empty_requests_do_not_offer_dismiss_all() {
    let mut view = menu(&snapshot(&[]), None, None);
    let before = view.clone();
    insert_requests(&mut view, Vec::new(), Vec::new(), now());
    assert_eq!(view, before);
}

#[test]
fn directives_line_sits_under_the_title_and_only_when_a_card_is_open() {
    let mut view = menu(&snapshot(&[]), None, None);
    let before = view.clone();
    insert_directives_line(&mut view, None);
    assert_eq!(view, before);
    insert_directives_line(&mut view, Some("Directives: 4 to review \u{b7} confirms 5h".into()));
    assert!(matches!(&view.items[0], Item::Title(_)));
    assert_eq!(
        view.items[1],
        Item::Line { text: Styled::plain("Directives: 4 to review \u{b7} confirms 5h"), indent: 0 }
    );
    assert_eq!(view.items.len(), before.items.len() + 1);
}

#[test]
fn request_choices_are_limited_to_three_and_require_an_available_chat() {
    use mast_proto::work_outline_user_actions::{RequestOption, UserActionKind};
    let options: Vec<_> = (0..5).map(|id| RequestOption {
        id: id.to_string(), label: format!("Option {id}"), detail: None, recommended: false,
    }).collect();
    let actions = request_actions(UserActionKind::Choose, &options, true);
    assert_eq!(actions.len(), 3);
    assert_eq!(actions[2].1, RequestDecision::Choose("2".into()));
    assert!(request_actions(UserActionKind::Choose, &options, false).is_empty());
    assert_eq!(request_actions(UserActionKind::Approve, &[], true).len(), 2);
}

#[test]
fn chat_rows_use_shared_status_styles() {
    for state in [RunState::Working, RunState::Awaiting, RunState::Errored, RunState::IdleBackground] {
        let inputs = [input("status", state, 1, None)];
        let snapshot = snapshot(&inputs);
        let view = menu(&snapshot, None, None);
        let text = view.items.iter().find_map(|item| match item {
            Item::Chat { text, .. } => Some(text),
            _ => None,
        }).expect("chat row");
        let status = crate::status_style::Status::from(state);
        let style = crate::status_style::status_style(status, crate::theme::Appearance::Dark);
        assert!(text.text.starts_with(style.glyph));
        assert_eq!(text.spans.first().unwrap().tone, Tone::Status(status));
    }
}

#[gpui::test]
fn menu_bar_usage_only_and_needs_you_opt_in(_cx: &mut gpui::TestAppContext) {
    let snapshot = snapshot(&[input("waiting", RunState::Awaiting, 2, None), input("running", RunState::Working, 1, None)]);
    let input = MenuInput { snapshot: &snapshot, interrupted: None, usage: UsageView::Accounts(&[]), pending: None, light: AppLight::Input, now: now() };
    let default = build_usage_menu(&input, false, &Utc);
    let labels = texts(&default);
    assert_eq!(labels, ["Mast", "Usage", "no accounts signed in", "---", "Open Mast"]);
    assert_eq!(default.glyph.light, AppLight::Idle);
    let opted_in = texts(&build_usage_menu(&input, true, &Utc));
    assert!(opted_in.iter().any(|s| s.starts_with("Needs you")));
    assert!(opted_in.iter().any(|s| s.contains("chat waiting")));
    assert!(!opted_in.iter().any(|s| s.contains("chat running")));
}

fn glyph() -> Glyph {
    Glyph { light: AppLight::Idle, ring: false, bars: GlyphBars::default() }
}

fn sync_view(glyph: Glyph, tooltip: &str, line: &str) -> MenuView {
    MenuView {
        glyph,
        tooltip: tooltip.into(),
        items: vec![Item::Title("Mast".into()), Item::Line { text: Styled::plain(line), indent: 0 }],
    }
}

#[test]
fn time_only_changes_do_not_rebuild_a_closed_menu() {
    let mut sync = MenuSync::default();
    let first = sync.apply(&sync_view(glyph(), "tip", "2m ago"));
    assert_eq!(first, SyncPlan { set_icon: true, set_tooltip: true, rebuild_menu: false });
    for minutes in 3..30 {
        let plan = sync.apply(&sync_view(glyph(), "tip", &format!("{minutes}m ago")));
        assert_eq!(plan, SyncPlan::default());
    }
}

#[test]
fn glyph_change_updates_the_icon_only() {
    let mut sync = MenuSync::default();
    let a = glyph();
    sync.apply(&sync_view(a, "tip", "x"));
    let b = Glyph { light: AppLight::Error, ..a };
    assert_ne!(a, b);
    let plan = sync.apply(&sync_view(b, "tip", "x"));
    assert_eq!(plan, SyncPlan { set_icon: true, set_tooltip: false, rebuild_menu: false });
}

#[test]
fn opening_builds_from_the_latest_view_and_open_menu_tracks_changes() {
    let mut sync = MenuSync::default();
    sync.apply(&sync_view(glyph(), "tip", "old"));
    sync.apply(&sync_view(glyph(), "tip", "latest"));
    let opened = sync.will_open(false).cloned().expect("stale menu fills on open");
    assert_eq!(opened, sync_view(glyph(), "tip", "latest"));
    assert!(sync.will_open(false).is_none(), "already current");
    // While open, a change rebuilds immediately.
    assert!(sync.apply(&sync_view(glyph(), "tip", "newer")).rebuild_menu);
    sync.did_close();
    assert!(!sync.apply(&sync_view(glyph(), "tip", "newest")).rebuild_menu);
    assert!(sync.will_open(false).is_some());
}

// --- last good usage -----------------------------------------------------------

fn keyed(key: &str, windows: Vec<UsageWindow>) -> UsageAccount {
    UsageAccount {
        name: "Default \u{b7} Claude Code".into(),
        windows,
        note: None,
        hard_cap: None,
        key: Some(key.into()),
        default_login: true,
        stale: None,
    }
}

fn fold(cache: &mut LastGoodUsage, rows: Vec<UsageAccount>, at: DateTime<Utc>) -> Vec<UsageAccount> {
    cache.apply(rows, vec![], StaleReason::RefreshFailed, at)
}

#[test]
fn last_good_usage_carries_a_failed_list_and_drops_a_signed_out_login() {
    let good = account("x", 0.28, 0.40).windows;
    let mut cache = LastGoodUsage::default();
    let mut managed = keyed("m", good.clone());
    managed.default_login = false;
    let shown = fold(&mut cache, vec![keyed("a", good.clone()), managed.clone()], now());
    // The Default list fails; the managed list still answers.
    let carried: Vec<_> = shown.iter().filter(|row| row.default_login).cloned().collect();
    let rows = cache.apply(vec![managed], carried, StaleReason::of_error("429"), now());
    assert_eq!(rows[0].windows, good);
    assert_eq!(rows[0].stale.unwrap().reason, StaleReason::RateLimited);
    assert_eq!(rows[1].stale, None);
}

#[test]
fn last_good_usage_fills_empty_and_partial_refreshes_with_a_fixed_reason() {
    let good = account("x", 0.28, 0.40).windows;
    let mut cache = LastGoodUsage::default();
    let sampled = now() - chrono::Duration::minutes(20);
    assert_eq!(fold(&mut cache, vec![keyed("a", good.clone())], sampled)[0].stale, None);

    let empty = fold(&mut cache, vec![keyed("a", vec![])], now());
    assert_eq!(empty[0].windows, good);
    assert_eq!(empty[0].stale, Some(StaleUsage { reason: StaleReason::Empty, sampled_at: sampled }));
    let lines = texts(&menu(&snapshot(&[]), Some(&empty), None));
    assert!(lines.iter().any(|l| l == "stale \u{2014} no usage data, from 20m ago"), "{lines:?}");

    let partial = fold(&mut cache, vec![keyed("a", good[..1].to_vec())], now());
    assert_eq!(partial[0].windows.len(), 2);
    assert_eq!(partial[0].stale.unwrap().reason, StaleReason::Partial);

    let mut shown = empty.clone();
    cache.failed(&mut shown, StaleReason::of_error("HTTP 429 Too Many Requests"), now());
    assert_eq!(shown[0].stale.unwrap().reason, StaleReason::RateLimited);
    // The failure's text never reaches the menu.
    let lines = texts(&menu(&snapshot(&[]), Some(&shown), None)).join("\n");
    assert!(lines.contains("rate limited") && !lines.contains("Too Many"), "{lines}");
}

#[test]
fn last_good_usage_expires_at_its_bound_and_never_crosses_logins() {
    let good = account("x", 0.28, 0.40).windows;
    let mut cache = LastGoodUsage::default();
    let sampled = now() - chrono::Duration::seconds(USAGE_LAST_GOOD_MAX_SECS);
    fold(&mut cache, vec![keyed("a", good.clone())], sampled);
    // At the bound it still shows; a second later it does not.
    assert_eq!(fold(&mut cache, vec![keyed("a", vec![])], now())[0].windows, good);
    let later = now() + chrono::Duration::seconds(1);
    let shown = fold(&mut cache, vec![keyed("a", vec![])], later);
    assert!(shown[0].windows.is_empty() && shown[0].stale.is_none());
    // A displayed stale row ages out on its own, without a refresh.
    let mut held = keyed("a", good.clone());
    held.stale = Some(StaleUsage { reason: StaleReason::Empty, sampled_at: sampled - chrono::Duration::seconds(1) });
    let lines = texts(&menu(&snapshot(&[]), Some(&[held]), None));
    assert!(lines.iter().any(|l| l == "usage unavailable \u{2014} last reading expired"), "{lines:?}");
    assert!(!lines.iter().any(|l| l.contains("28%")), "{lines:?}");

    let mut cache = LastGoodUsage::default();
    fold(&mut cache, vec![keyed("a", good.clone())], now());
    // A switch drops the old login's sample; switching back does not revive it.
    assert!(fold(&mut cache, vec![keyed("b", vec![])], now())[0].windows.is_empty());
    assert!(fold(&mut cache, vec![keyed("a", vec![])], now())[0].windows.is_empty());
    // A row with no usable login never borrows a sample.
    fold(&mut cache, vec![keyed("a", good)], now());
    let mut signed_out = keyed("a", vec![]);
    signed_out.key = None;
    assert!(fold(&mut cache, vec![signed_out], now())[0].windows.is_empty());
}

fn stale_row(key: &str, session: f32, age_secs: i64) -> UsageAccount {
    let mut row = keyed(key, account("x", session, 0.1).windows);
    row.stale = Some(StaleUsage {
        reason: StaleReason::RefreshFailed,
        sampled_at: now() - chrono::Duration::seconds(age_secs),
    });
    row
}

#[test]
fn an_expired_sample_draws_no_bar_no_warning_and_no_tooltip_percentage() {
    let expired = stale_row("a", 0.91, USAGE_LAST_GOOD_MAX_SECS + 1);
    assert!(expired.expired(now()));
    assert_eq!(GlyphBars::from_usage(Some(std::slice::from_ref(&expired)), now()).len, 0);
    let snap = snapshot(&[]);
    let view = build_menu(
        &MenuInput { snapshot: &snap, interrupted: None, usage: UsageView::Accounts(&[expired]), pending: None, light: AppLight::Idle, now: now() },
        &Utc,
    );
    assert!(!view.tooltip.contains("91%") && view.tooltip.contains(LAST_READING_EXPIRED), "{}", view.tooltip);
    assert!(!texts(&view).iter().any(|l| l.contains("near limit")), "{:?}", texts(&view));
}

#[test]
fn a_stale_sample_is_marked_in_the_tooltip_and_the_near_limit_warning() {
    let stale = stale_row("a", 0.91, 20 * 60);
    assert!(!stale.expired(now()));
    assert_eq!(GlyphBars::from_usage(Some(std::slice::from_ref(&stale)), now()).len, 1);
    let snap = snapshot(&[]);
    let view = build_menu(
        &MenuInput { snapshot: &snap, interrupted: None, usage: UsageView::Accounts(&[stale]), pending: None, light: AppLight::Idle, now: now() },
        &Utc,
    );
    assert!(view.tooltip.contains("91% (stale, 20m ago)"), "{}", view.tooltip);
    assert!(texts(&view).iter().any(|l| l.contains("near limit (stale)")), "{:?}", texts(&view));
}

#[test]
fn a_login_that_says_why_it_has_no_windows_is_a_failure_not_a_stale_sample() {
    let good = account("x", 0.28, 0.40).windows;
    let mut cache = LastGoodUsage::default();
    fold(&mut cache, vec![keyed("a", good)], now());
    let mut expired = keyed("a", vec![]);
    expired.note = Some("token expired \u{2014} start a chat on this account to refresh it".into());
    let shown = fold(&mut cache, vec![expired], now());
    assert!(shown[0].windows.is_empty() && shown[0].stale.is_none());
    assert!(shown[0].note.as_deref().unwrap().starts_with("token expired"));
    // The sample is gone: a later empty refresh with no note has nothing to borrow.
    assert!(fold(&mut cache, vec![keyed("a", vec![])], now())[0].windows.is_empty());
}

#[test]
fn a_managed_row_key_changes_with_the_signed_in_identity() {
    let managed = |email: &str| mast_proto::ManagedAccountsSnapshot {
        accounts: vec![mast_proto::ManagedAccount {
            id: "home1".into(),
            harness: HarnessId::ClaudeCode,
            label: "proj".into(),
            email: Some(email.into()),
            signed_in: true,
            plan_label: None,
            usage_windows: vec![],
            usage_note: None,
        }],
        ..Default::default()
    };
    let key = |email: &str| usage_accounts(None, Some(&managed(email)))[0].key.clone().unwrap();
    assert_eq!(key("a@x.com"), key("A@x.com"));
    assert_ne!(key("a@x.com"), key("b@x.com"));
    assert!(!key("a@x.com").contains("a@x.com"), "the identity is hashed");
}

#[test]
fn antigravity_menu_bar_windows_show_all_groups_with_distinct_labels_and_clean_resets() {
    let agy_windows = vec![
        mast_proto::AgentUsageWindow {
            label: "Gemini Models · 5h".into(),
            used_fraction: 0.36,
            resets_at: Some(now() + chrono::Duration::hours(3)),
        },
        mast_proto::AgentUsageWindow {
            label: "Gemini Models · Week".into(),
            used_fraction: 0.10,
            resets_at: Some(now() + chrono::Duration::days(6)),
        },
        mast_proto::AgentUsageWindow {
            label: "Claude and GPT models · 5h".into(),
            used_fraction: 0.0,
            resets_at: None,
        },
        mast_proto::AgentUsageWindow {
            label: "Claude and GPT models · Week".into(),
            used_fraction: 0.0,
            resets_at: None,
        },
    ];
    let rendered = windows_of(&agy_windows);
    let labels: Vec<&str> = rendered.iter().map(|w| w.label.as_str()).collect();
    assert_eq!(labels, ["gem 5h", "gem wk", "cla 5h", "cla wk"]);
    // Absent reset (normalized from epoch-zero) never renders "resetting" or "1970".
    let reset_text = format_reset(rendered[2].resets_at, now(), &Utc);
    assert!(reset_text.is_empty(), "expected empty reset, got {reset_text:?}");
}
