//! The Space status section (design §8.4) and the Global roll-up (§9.6).
//!
//! Both have a pure half (tested on plain values) and a reader that gathers
//! the values from the registry.
//!
//! Space status: read from the Space Manager (`space-manager-v1`), the one
//! Space-level role, and its `space-status` record (a typed JSON body on the
//! Space root): its summary, then one compact line per project, then its
//! asks that are still open Required Actions. It is present only when the
//! Space's settings ask for it and the Space has an enabled Space Manager.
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
use mast_proto::artifacts::{ArtifactRevision, ArtifactView};
use mast_proto::{SpaceProjectStatus, StandingRole, UserActionRequestView, WorkOutlineActorKind};

use crate::briefing_feed;
use crate::workspace_host::WorkspaceHost;

/// Project lines shown before "+N more".
pub const MAX_PROJECT_LINES: usize = 20;
/// One project line.
pub const MAX_PROJECT_LINE_CHARS: usize = 200;
/// The summary line.
pub const MAX_SUMMARY_CHARS: usize = 300;
/// A state or blocker excerpt inside a project line.
const MAX_STATE_CHARS: usize = 120;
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

/// The section and the asks it adds to the edition.
#[derive(Debug, Clone, PartialEq, Default)]
pub struct SpaceStatus {
    pub section: SpaceStatusSection,
    pub asks: Vec<EditionAsk>,
}

/// The summary when the Space Manager is on but has published no status yet.
pub const NO_STATUS_YET: &str = "Space Manager on; no Space status yet";
/// The summary when the newest trusted status exists but fails to read or
/// to validate. The pin still links it, so it can be opened and fixed.
pub const STATUS_UNREADABLE: &str = "Space Manager on; its latest Space status can't be read";

/// What the section is built from.
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum StatusRecord<'a> {
    /// No trusted revision exists.
    Missing,
    /// A trusted revision exists but fails to read or to validate.
    Unreadable,
    Read(&'a mast_proto::SpaceStatus),
}

/// Which open Required Actions an ask may link: those raised by a chat that
/// holds or held the Space Manager role. `items` (the Space's outline) places
/// each request's item under a project (one the record lists, or an item
/// marked as a project), so an ask naming one project never links a request
/// inside another. A request outside every project still matches.
#[derive(Debug, Clone, Copy)]
pub struct AskScope<'a> {
    pub role: &'a StandingRole,
    pub items: &'a [mast_proto::WorkItemView],
    pub requests: &'a [UserActionRequestView],
}

impl AskScope<'_> {
    fn by_space_manager(&self, request: &UserActionRequestView) -> bool {
        let chat = request.chat_id.as_str();
        let holder = self.role.current_chat_id.as_deref() == Some(chat) || self.role.chain.iter().any(|c| c == chat);
        !chat.is_empty() && holder
    }
}

/// The listed project whose subtree holds `item` (the nearest), if any.
fn project_of<'a>(
    item: &str,
    parents: &HashMap<&'a str, Option<&'a str>>,
    projects: &HashSet<&'a str>,
) -> Option<&'a str> {
    let mut seen = HashSet::new();
    let mut current = parents.get_key_value(item).map(|(k, _)| *k);
    while let Some(id) = current
        && seen.insert(id)
    {
        if projects.contains(id) {
            return Some(id);
        }
        current = parents.get(id).copied().flatten();
    }
    None
}

fn when(ms: i64, tz: Tz) -> String {
    Utc.timestamp_millis_opt(ms)
        .single()
        .map_or_else(String::new, |t| t.with_timezone(&tz).format("%b %-d %H:%M").to_string())
}

fn plural(n: u32, one: &str, many: &str) -> String {
    format!("{n} {}", if n == 1 { one } else { many })
}

/// One compact line for a project as the Space Manager last saw it.
fn project_line(project: &SpaceProjectStatus, tz: Tz) -> String {
    let name = briefing_feed::plain_text(&project.name);
    let name = if name.trim().is_empty() { project.item_id.as_str() } else { name.trim() };
    let mut parts = vec![name.to_owned()];
    let state = one_line(&project.state, MAX_STATE_CHARS);
    if !state.is_empty() {
        parts.push(state);
    }
    if project.total > 0 {
        parts.push(format!("{}/{} done", project.done, project.total));
    }
    if let Some(blocker) = project.blockers.iter().map(|b| one_line(b, MAX_STATE_CHARS)).find(|b| !b.is_empty()) {
        parts.push(format!("blocked: {blocker}"));
    }
    if project.open_actions > 0 {
        parts.push(plural(project.open_actions, "open action", "open actions"));
    }
    if let Some(since) = project.stale_since_ms {
        parts.push(format!("quiet since {}", when(since, tz)));
    }
    let mut line = parts.join(" · ");
    if let Some(digest) = &project.last_digest
        && digest.at_ms > 0
    {
        line.push_str(&format!(" (updated {})", when(digest.at_ms, tz)));
    }
    one_line(&line, MAX_PROJECT_LINE_CHARS)
}

/// Build the section from the Space Manager's status record. Each ask is
/// kept only while a Required Action with its `dedupeKey`, raised by the
/// Space Manager and not inside another project than the ask names, is open,
/// so the section never lists one already answered; it links that action's
/// card (the oldest when several match). Pure.
pub fn space_status(record: StatusRecord<'_>, pin: Option<ArtifactPin>, scope: &AskScope<'_>, tz: Tz) -> SpaceStatus {
    let record = match record {
        StatusRecord::Read(record) => record,
        StatusRecord::Missing | StatusRecord::Unreadable => {
            let (summary, artifact) = match record {
                StatusRecord::Unreadable => (STATUS_UNREADABLE, pin),
                _ => (NO_STATUS_YET, None),
            };
            return SpaceStatus {
                section: SpaceStatusSection { artifact, summary: summary.into(), project_lines: vec![] },
                asks: vec![],
            };
        }
    };
    let summary = match one_line(&record.summary, MAX_SUMMARY_CHARS) {
        s if s.is_empty() => {
            let n = u32::try_from(record.projects.len()).unwrap_or(u32::MAX);
            format!("{} as of {}", plural(n, "project", "projects"), when(record.updated_at_ms, tz))
        }
        s => s,
    };
    let mut project_lines: Vec<String> =
        record.projects.iter().take(MAX_PROJECT_LINES).map(|p| project_line(p, tz)).collect();
    if record.projects.len() > MAX_PROJECT_LINES {
        project_lines.push(format!("+{} more", record.projects.len() - MAX_PROJECT_LINES));
    }

    let parents: HashMap<&str, Option<&str>> =
        scope.items.iter().map(|i| (i.id.as_str(), i.parent_work_item_id.as_deref())).collect();
    let projects: HashSet<&str> = record
        .projects
        .iter()
        .map(|p| p.item_id.as_str())
        .chain(scope.items.iter().filter(|i| i.is_project).map(|i| i.id.as_str()))
        .collect();
    let mut open: Vec<&UserActionRequestView> =
        scope.requests.iter().filter(|r| r.is_unresolved() && scope.by_space_manager(r)).collect();
    open.sort_by(|a, b| (a.created_at, &a.id).cmp(&(b.created_at, &b.id)));
    let mut keys = HashSet::new();
    let asks = record
        .asks
        .iter()
        .filter_map(|ask| {
            let key = ask.dedupe_key.trim();
            let named = ask.project.as_deref().map(str::trim).filter(|p| !p.is_empty());
            let request = open.iter().find(|r| {
                r.dedupe_key.as_deref().unwrap_or(r.id.as_str()) == key
                    && named.is_none_or(|p| project_of(&r.work_item_id, &parents, &projects).is_none_or(|q| q == p))
            })?;
            keys.insert(key.to_owned()).then(|| {
                let title = if ask.title.trim().is_empty() { &request.text } else { &ask.title };
                let detail = Some(ask.detail.as_str())
                    .filter(|d| !d.trim().is_empty())
                    .or(request.info.as_deref())
                    .map(|d| fit(d, limits::MAX_ASK_DETAIL_CHARS));
                let actions: Vec<&str> = if ask.actions.is_empty() {
                    request.options.iter().map(|o| o.label.as_str()).collect()
                } else {
                    ask.actions.iter().map(String::as_str).collect()
                };
                EditionAsk {
                    key: key.to_owned(),
                    source: AskSource::RequiredAction {
                        work_item_id: request.work_item_id.clone(),
                        request_id: request.id.clone(),
                        task: None,
                    },
                    title: fit(title, limits::MAX_ASK_TEXT_CHARS),
                    detail,
                    actions: actions.into_iter().take(6).map(|a| fit(a, limits::MAX_LINK_TEXT_CHARS)).collect(),
                    state: AskState::Open,
                    card: Some(request.id.clone()),
                }
            })
        })
        .take(limits::MAX_ASKS)
        .collect();

    SpaceStatus { section: SpaceStatusSection { artifact: pin, summary, project_lines }, asks }
}

/// The newest revision of a `space-status` artifact written by a chat that
/// holds or held `role` (the Space's Space Manager role). A revision by
/// anyone else, or by a chat that only used the role name, never counts,
/// and a later edit by such a chat never hides the last genuine one. Pure.
pub fn trusted_space_status_revision(role: &StandingRole, artifact: &ArtifactView) -> Option<u32> {
    let holder = |chat: &str| role.current_chat_id.as_deref() == Some(chat) || role.chain.iter().any(|c| c == chat);
    artifact
        .revisions
        .iter()
        .find(|r| r.by.kind == WorkOutlineActorKind::Agent && r.by.chat_id.as_deref().is_some_and(holder))
        .map(|r| r.id)
}

/// The Space status artifact the section reads, with its trusted revision:
/// the live, Space-level (`space-status` role, no work item) artifact whose
/// trusted revision is newest. Pure.
pub fn newest_space_status<'a>(
    role: &StandingRole,
    artifacts: &'a [ArtifactView],
) -> Option<(&'a ArtifactView, ArtifactRevision)> {
    artifacts
        .iter()
        .filter(|a| a.archived_at.is_none() && a.work_item_id.is_none())
        .filter(|a| a.role.as_deref().is_some_and(mast_proto::is_space_status_role))
        .filter_map(|a| {
            let id = trusted_space_status_revision(role, a)?;
            Some((a, a.revisions.iter().find(|r| r.id == id)?.clone()))
        })
        .max_by_key(|(a, r)| (r.at, a.id.clone()))
}

/// Read the Space status from the registry: the Space's Space Manager
/// (`space-manager-v1`) and its newest trusted `space-status` record.
/// `read` returns that revision's parsed record (the live pass caches it).
/// `None` when the Space has no enabled Space Manager.
pub fn read_space_status(
    workspace: &WorkspaceHost,
    space_id: &str,
    read: &mut dyn FnMut(&str, u32) -> Option<mast_proto::SpaceStatus>,
    tz: Tz,
) -> Option<SpaceStatus> {
    let role = workspace.space_manager(space_id).filter(StandingRole::is_enabled_space_manager)?;
    let artifacts = workspace.artifacts_of_space(space_id);
    let newest = newest_space_status(&role, &artifacts);
    let pin = newest.as_ref().map(|(artifact, revision)| ArtifactPin {
        artifact_id: artifact.id.clone(),
        revision: revision.id,
        device_id: artifact.device_id.clone(),
        run_at: revision.at,
    });
    let parsed = newest.as_ref().map(|(artifact, revision)| read(&artifact.id, revision.id));
    let record = match &parsed {
        None => StatusRecord::Missing,
        Some(None) => StatusRecord::Unreadable,
        Some(Some(record)) => StatusRecord::Read(record),
    };
    let snapshot = mast_doc::materialize_work_outline(space_id, &workspace.work_outline_inputs(space_id));
    let scope = AskScope { role: &role, items: &snapshot.items, requests: &snapshot.user_action_requests };
    Some(space_status(record, pin, &scope, tz))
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
