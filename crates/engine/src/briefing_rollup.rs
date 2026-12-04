//! The Space status section (design §8.4) and the Global roll-up (§9.6).
//!
//! Both have a pure half (tested on plain values) and a reader that gathers
//! the values from the registry.
//!
//! Space status: Mast has no Space-level Manager yet, only one Manager per
//! project item, each keeping a `manager-status` record. The section is
//! therefore built from the project Managers of the Space: the summary is
//! the shallowest project's goals line, then one compact line per project.
//! It is present only when the Space's settings ask for it and at least one
//! Manager is in the Space.
//!
//! Global roll-up: one row per opted-in Space (enabled and
//! `includeInGlobal`), read from the Space's synced edition. A Space whose
//! home device is offline shows its last edition's line, marked as such.
//! The Global edition is assembled where it is read and never synced.

use std::collections::{HashMap, HashSet};

use chrono::{Duration, NaiveDate, TimeZone, Utc};
use chrono_tz::Tz;
use mast_proto::briefing::{
    ArtifactPin, AskSource, AskState, BriefingEdition, BriefingScope, BriefingSettings, EditionAsk,
    GlobalSpaceRow, KIND_BRIEFING_EDITION, KIND_BRIEFING_SETTINGS, SpaceStatusSection, limits,
};
use mast_proto::{StandingRoleKind, UserActionRequestView, WorkItemEffectiveStatus, WorkItemView};

use crate::briefing::BriefingKind;
use crate::briefing_feed;
use crate::workspace_host::WorkspaceHost;

/// Project lines shown before "+N more".
pub const MAX_PROJECT_LINES: usize = 20;
/// One project line.
pub const MAX_PROJECT_LINE_CHARS: usize = 200;
/// The summary line.
pub const MAX_SUMMARY_CHARS: usize = 300;
/// A goals excerpt inside a project line.
const MAX_GOALS_CHARS: usize = 120;
/// A home device unseen for this long is offline for the roll-up.
pub const HOME_OFFLINE_MS: i64 = 10 * 60_000;
/// How far back an offline home's last edition is looked for.
const OFFLINE_LOOKBACK_DAYS: i64 = 7;

fn fit(text: &str, max: usize) -> String {
    briefing_feed::finish_markdown(&briefing_feed::cap_chars(text, max), 4 * max)
}

/// One plain line: markdown reduced to text, whitespace collapsed.
fn one_line(text: &str, max: usize) -> String {
    let plain = briefing_feed::plain_text(text);
    let joined = plain.split_whitespace().collect::<Vec<_>>().join(" ");
    fit(&joined, max)
}

// ── Space status ────────────────────────────────────────────────────────────

/// One managed project, as the status section reads it.
#[derive(Debug, Clone, PartialEq)]
pub struct ProjectStatus {
    pub item_id: String,
    pub title: String,
    pub status: WorkItemEffectiveStatus,
    pub depth: u32,
    /// The newest trusted revision of the Manager's status record.
    pub pin: Option<ArtifactPin>,
    /// The first line of its "Goals and priorities" section.
    pub goals: Option<String>,
    /// When that revision was published.
    pub updated_at: Option<i64>,
}

/// The section and the asks it adds to the edition.
#[derive(Debug, Clone, PartialEq, Default)]
pub struct SpaceStatus {
    pub section: SpaceStatusSection,
    pub asks: Vec<EditionAsk>,
}

/// The first content line of the status record's "Goals and priorities"
/// section, as plain text. `None` when the section is missing or says
/// `None`.
pub fn goals_line(record: &str) -> Option<String> {
    let heading = mast_proto::MANAGER_STATUS_SECTIONS[0];
    let is_heading = |l: &str| l.trim_start().starts_with("## ") && l.trim().trim_start_matches('#').trim() == heading;
    let mut lines = record.lines().skip_while(|l| !is_heading(l));
    lines.next()?;
    let line = lines
        .take_while(|l| !l.trim_start().starts_with("## "))
        .map(|l| l.trim().trim_start_matches(['-', '*', '+']).trim())
        .find(|l| !l.is_empty())?;
    let line = one_line(line, MAX_GOALS_CHARS);
    (!line.is_empty() && !line.eq_ignore_ascii_case("none")).then_some(line)
}

fn status_label(status: WorkItemEffectiveStatus) -> &'static str {
    match status {
        WorkItemEffectiveStatus::Active => "active",
        WorkItemEffectiveStatus::UserActionRequired => "needs you",
        WorkItemEffectiveStatus::Completed => "completed",
        WorkItemEffectiveStatus::Pending => "pending",
    }
}

fn when(ms: i64, tz: Tz) -> String {
    Utc.timestamp_millis_opt(ms)
        .single()
        .map_or_else(String::new, |t| t.with_timezone(&tz).format("%b %-d %H:%M").to_string())
}

/// Build the section from the Space's managed projects. `requests` are the
/// Space's Required Actions; `subtree` maps each managed project to the ids
/// of the items under it (itself included). Pure.
pub fn space_status(
    projects: &[ProjectStatus],
    subtree: &HashMap<String, HashSet<String>>,
    requests: &[UserActionRequestView],
    tz: Tz,
) -> Option<SpaceStatus> {
    if projects.is_empty() {
        return None;
    }
    let mut ordered: Vec<&ProjectStatus> = projects.iter().collect();
    ordered.sort_by(|a, b| (a.depth, &a.title, &a.item_id).cmp(&(b.depth, &b.title, &b.item_id)));
    let lead = ordered.iter().find(|p| p.goals.is_some()).copied();
    let summary = match lead {
        Some(p) => one_line(p.goals.as_deref().unwrap_or_default(), MAX_SUMMARY_CHARS),
        None => {
            let n = ordered.len();
            fit(&format!("{n} managed project{}; no status record yet", if n == 1 { "" } else { "s" }), MAX_SUMMARY_CHARS)
        }
    };
    let mut project_lines: Vec<String> = ordered
        .iter()
        .take(MAX_PROJECT_LINES)
        .map(|p| {
            let mut line = format!("{} · {}", briefing_feed::plain_text(&p.title).trim(), status_label(p.status));
            if let Some(goals) = &p.goals {
                line.push_str(" · ");
                line.push_str(goals);
            }
            if let Some(at) = p.updated_at {
                line.push_str(&format!(" (updated {})", when(at, tz)));
            }
            one_line(&line, MAX_PROJECT_LINE_CHARS)
        })
        .collect();
    if ordered.len() > MAX_PROJECT_LINES {
        project_lines.push(format!("+{} more", ordered.len() - MAX_PROJECT_LINES));
    }

    let managed: HashSet<&str> = ordered
        .iter()
        .flat_map(|p| subtree.get(&p.item_id).into_iter().flatten().map(String::as_str))
        .collect();
    let mut open: Vec<&UserActionRequestView> =
        requests.iter().filter(|r| r.is_unresolved() && managed.contains(r.work_item_id.as_str())).collect();
    open.sort_by(|a, b| (a.created_at, &a.id).cmp(&(b.created_at, &b.id)));
    let mut keys = HashSet::new();
    let asks = open
        .into_iter()
        .filter_map(|request| {
            let key = request.dedupe_key.clone().unwrap_or_else(|| request.id.clone());
            keys.insert(key.clone()).then(|| EditionAsk {
                key,
                source: AskSource::RequiredAction { work_item_id: request.work_item_id.clone(), request_id: request.id.clone() },
                title: fit(&request.text, limits::MAX_ASK_TEXT_CHARS),
                detail: request.info.as_deref().map(|d| fit(d, limits::MAX_ASK_DETAIL_CHARS)),
                actions: request.options.iter().take(6).map(|o| fit(&o.label, limits::MAX_LINK_TEXT_CHARS)).collect(),
                state: AskState::Open,
                card: Some(request.id.clone()),
            })
        })
        .take(limits::MAX_ASKS)
        .collect();

    Some(SpaceStatus {
        section: SpaceStatusSection { artifact: lead.and_then(|p| p.pin.clone()), summary, project_lines },
        asks,
    })
}

/// Read the Space status from the registry: the Managers of the Space's
/// live project items and their newest trusted status records. `goals`
/// returns the goals line of one revision (the live pass caches it).
/// `None` when the Space has no Manager.
pub fn read_space_status(
    workspace: &WorkspaceHost,
    space_id: &str,
    goals: &mut dyn FnMut(&str, u32) -> Option<String>,
    tz: Tz,
) -> Option<SpaceStatus> {
    let snapshot = mast_doc::materialize_work_outline(space_id, &workspace.work_outline_inputs(space_id));
    let items: HashMap<&str, &WorkItemView> =
        snapshot.items.iter().filter(|i| i.archived_at.is_none()).map(|i| (i.id.as_str(), i)).collect();
    let mut projects = Vec::new();
    let mut seen = HashSet::new();
    for role in workspace.standing_roles() {
        if role.role != StandingRoleKind::Manager || !seen.insert(role.scope_item_id.clone()) {
            continue;
        }
        let Some(item) = items.get(role.scope_item_id.as_str()) else { continue };
        let mut project = ProjectStatus {
            item_id: item.id.clone(),
            title: item.title.clone(),
            status: item.effective_status,
            depth: item.depth,
            pin: None,
            goals: None,
            updated_at: None,
        };
        if let Some(artifact) = crate::manager_status::status_artifact(workspace, space_id, &item.id)
            && let Some(revision) = BriefingKind::ManagerStatus.newest_trusted(workspace, &artifact)
        {
            let at = artifact.revisions.iter().find(|r| r.id == revision).map_or(0, |r| r.at);
            project.pin = Some(ArtifactPin {
                artifact_id: artifact.id.clone(),
                revision,
                device_id: artifact.device_id.clone(),
                run_at: at,
            });
            project.updated_at = Some(at);
            project.goals = goals(&artifact.id, revision);
        }
        projects.push(project);
    }
    if projects.is_empty() {
        return None;
    }
    let mut children: HashMap<&str, Vec<&str>> = HashMap::new();
    for item in items.values() {
        if let Some(parent) = item.parent_work_item_id.as_deref() {
            children.entry(parent).or_default().push(item.id.as_str());
        }
    }
    let subtree: HashMap<String, HashSet<String>> = projects
        .iter()
        .map(|p| {
            let mut ids = HashSet::new();
            let mut stack = vec![p.item_id.as_str()];
            while let Some(id) = stack.pop() {
                if ids.insert(id.to_owned()) {
                    stack.extend(children.get(id).into_iter().flatten().copied());
                }
            }
            (p.item_id.clone(), ids)
        })
        .collect();
    space_status(&projects, &subtree, &snapshot.user_action_requests, tz)
}

/// Add the Space status to an assembled edition: the section, then its
/// asks after the edition's own, deduplicated by key. Asks resolved since
/// were already carried by the assembler.
pub fn apply_space_status(edition: &mut BriefingEdition, status: SpaceStatus) {
    let mut keys: HashSet<String> = edition.asks.iter().map(|a| a.key.clone()).collect();
    edition.space_status = Some(status.section);
    for ask in status.asks {
        if keys.insert(ask.key.clone()) {
            edition.asks.push(ask);
        }
    }
}

/// Keep yesterday's stored Space status on a re-assembled earlier edition:
/// the section as stored, and its Required Action asks that are still open
/// and not already listed.
pub fn carry_space_status(edition: &mut BriefingEdition, stored: &BriefingEdition, requests: &[UserActionRequestView]) {
    let Some(section) = &stored.space_status else { return };
    let mut keys: HashSet<String> = edition.asks.iter().map(|a| a.key.clone()).collect();
    edition.space_status = Some(section.clone());
    for ask in &stored.asks {
        let AskSource::RequiredAction { request_id, .. } = &ask.source else { continue };
        let open = requests.iter().any(|r| &r.id == request_id && r.is_unresolved());
        if open && ask.state == AskState::Open && keys.insert(ask.key.clone()) {
            edition.asks.push(ask.clone());
        }
    }
}

// ── Global roll-up ──────────────────────────────────────────────────────────

/// One opted-in Space as the roll-up reads it.
#[derive(Debug, Clone, PartialEq)]
pub struct SpaceInput {
    pub space_id: String,
    pub space_name: String,
    pub home_device_id: String,
    pub home_device_name: String,
    pub home_offline: bool,
    /// The edition shown: the Global date's, or (home offline) the newest
    /// within a week. `None`: nothing to show yet.
    pub edition: Option<BriefingEdition>,
}

/// The row's line: the headline section's headline, else "N of M reported".
pub fn space_line(edition: &BriefingEdition) -> String {
    let headline = edition
        .headline
        .as_ref()
        .and_then(|h| edition.sections.iter().find(|s| &s.task == h))
        .and_then(|s| s.digest.as_ref())
        .map(|d| d.headline.lines().map(str::trim).find(|l| !l.is_empty()).unwrap_or_default().to_owned())
        .filter(|l| !l.is_empty());
    match headline {
        Some(line) => one_line(&line, limits::MAX_HEADLINE_CHARS),
        None => format!("{} of {} reported", edition.counts.reported, edition.sections.len()),
    }
}

/// Add one row per Space to the Global edition, and each Space's open asks
/// to its asks (deduplicated by key). `asks_open` counts across all of them.
/// A Required Action ask counts only while its request is still unresolved
/// in `requests`: a stored edition (an offline home's especially) can lag
/// behind a resolution. Pure.
pub fn roll_up(global: &mut BriefingEdition, spaces: Vec<SpaceInput>, requests: &[UserActionRequestView]) {
    let unresolved: HashSet<&str> = requests.iter().filter(|r| r.is_unresolved()).map(|r| r.id.as_str()).collect();
    let still_open = |ask: &EditionAsk| match &ask.source {
        AskSource::RequiredAction { request_id, .. } => unresolved.contains(request_id.as_str()),
        _ => true,
    };
    let mut keys: HashSet<String> = global.asks.iter().map(|a| a.key.clone()).collect();
    let date = global.edition_date;
    let mut rows = Vec::new();
    for space in spaces {
        let mut row = GlobalSpaceRow {
            space_id: space.space_id,
            space_name: one_line(&space.space_name, limits::MAX_LINK_TEXT_CHARS),
            home_device_id: space.home_device_id,
            home_device_name: one_line(&space.home_device_name, limits::MAX_LINK_TEXT_CHARS),
            edition_date: date,
            line: String::new(),
            ask_keys: Vec::new(),
            counts: Default::default(),
            home_offline: space.home_offline,
        };
        match &space.edition {
            Some(edition) => {
                row.edition_date = edition.edition_date;
                row.line = space_line(edition);
                row.counts = edition.counts;
                for ask in edition.asks.iter().filter(|a| a.state == AskState::Open && still_open(a)) {
                    if !row.ask_keys.contains(&ask.key) {
                        row.ask_keys.push(ask.key.clone());
                    }
                    if keys.insert(ask.key.clone()) {
                        global.asks.push(ask.clone());
                    }
                }
            }
            None => row.line = "No edition yet".into(),
        }
        rows.push(row);
    }
    rows.sort_by(|a, b| (a.space_name.to_lowercase(), &a.space_id).cmp(&(b.space_name.to_lowercase(), &b.space_id)));
    global.spaces = rows;
    global.counts.asks_open =
        u32::try_from(global.asks.iter().filter(|a| a.state == AskState::Open).count()).unwrap_or(u32::MAX);
}

/// Whether `device_id` is offline for the roll-up, as this device sees it.
pub fn home_offline(me: &str, device_id: &str, last_seen: Option<i64>, now: i64) -> bool {
    device_id != me && last_seen.is_none_or(|at| now - at > HOME_OFFLINE_MS)
}

/// The roll-up's inputs from this device's view of the registry: every
/// Space briefing that is enabled and included in Global, of a live Space.
pub fn read_spaces(workspace: &WorkspaceHost, date: NaiveDate, now: i64) -> Vec<SpaceInput> {
    let me = workspace.device_id().to_owned();
    let spaces: HashMap<String, String> = workspace
        .read_spaces()
        .unwrap_or_default()
        .into_iter()
        .map(|s| {
            let name = s.name.clone().unwrap_or_else(|| s.path.rsplit('/').next().unwrap_or(&s.path).to_owned());
            (s.id, name)
        })
        .collect();
    let devices: HashMap<String, (String, Option<i64>)> = workspace
        .read_devices()
        .unwrap_or_default()
        .into_iter()
        .map(|d| (d.id, (d.name, d.last_seen_at.map(|t| t.timestamp_millis()))))
        .collect();
    workspace
        .briefing_rows::<BriefingSettings>(KIND_BRIEFING_SETTINGS, |_| true)
        .into_iter()
        .filter_map(|(_, row)| row.ok())
        .filter(|s| s.enabled && s.include_in_global)
        .filter_map(|settings| {
            let BriefingScope::Space { home_device_id, space_id } = &settings.scope else { return None };
            let space_name = spaces.get(space_id)?.clone();
            let (home_device_name, last_seen) = devices.get(home_device_id).cloned().unwrap_or_default();
            let offline = home_offline(&me, home_device_id, last_seen, now);
            let read = |d: NaiveDate| -> Option<BriefingEdition> {
                workspace.briefing_row(KIND_BRIEFING_EDITION, &BriefingEdition::row_key(&settings.scope, d)).ok().flatten()
            };
            let edition = read(date).or_else(|| {
                offline.then(|| (1..=OFFLINE_LOOKBACK_DAYS).find_map(|back| read(date - Duration::days(back)))).flatten()
            });
            Some(SpaceInput {
                space_id: space_id.clone(),
                space_name,
                home_device_id: home_device_id.clone(),
                home_device_name,
                home_offline: offline,
                edition,
            })
        })
        .collect()
}

#[cfg(test)]
#[path = "briefing_rollup_tests.rs"]
mod tests;
