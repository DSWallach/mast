//! The Mast Manager's all-Spaces Needs you list (the Item tab of the chat that
//! holds this device's Mast Manager role).
//!
//! Every other chat's Item tab lists the Needs you of its own item and what is
//! below it. The Mast Manager instead lists every open entry of every Space this
//! device syncs, Spaces hosted on paired devices included, with Space filter
//! chips and a banner for each host device that is offline. The designation is
//! device-local, so only this device's Mast Manager gets the view.
//!
//! Everything here is pure: the Shell feeds it state and draws the result.

use std::collections::HashMap;

use chrono::{DateTime, Utc};
use mast_proto::work_outline_user_actions::UserActionKind;

use super::required_actions::{RequestScope, SpaceSnapshot, pending_instruction_proposals};

/// Which Needs you list an Item tab shows: `None` hides the card.
///
/// The Mast Manager gets every Space (or the one its filter picks), with or
/// without an item of its own; any other chat gets its item's subtree, and a
/// chat without an item gets none.
pub(crate) fn needs_scope(
    is_mast_manager: bool,
    item: Option<(&str, &str)>,
    filter: Option<&str>,
) -> Option<RequestScope> {
    if is_mast_manager {
        return Some(match filter {
            Some(space) => RequestScope::Space(space.to_owned()),
            None => RequestScope::Global,
        });
    }
    let (space_id, item_id) = item?;
    Some(RequestScope::Subtree {
        space_id: space_id.to_owned(),
        item_id: item_id.to_owned(),
    })
}

/// One Space filter chip.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct SpaceCount {
    pub space_id: String,
    pub label: String,
    pub count: usize,
}

/// Open entries per Space, counted the way [`super::required_actions::needs_you_count`]
/// counts them: canonical open requests, chats awaiting input
/// (`native_spaces`: one Space id per such chat) and pending instruction
/// proposals. Spaces with nothing open are left out; the order is `spaces`'.
pub(crate) fn space_counts(spaces: &[SpaceSnapshot], native_spaces: &[&str]) -> Vec<SpaceCount> {
    let mut proposals: HashMap<&str, usize> = HashMap::new();
    for (space, _) in pending_instruction_proposals(spaces) {
        *proposals.entry(space.space_id.as_str()).or_default() += 1;
    }
    spaces
        .iter()
        .map(|space| {
            let requests = space
                .snapshot
                .user_action_requests
                .iter()
                .filter(|request| request.is_unresolved())
                .count();
            let native = native_spaces.iter().filter(|id| **id == space.space_id).count();
            SpaceCount {
                space_id: space.space_id.clone(),
                label: space.label.clone(),
                count: requests + native + proposals.get(space.space_id.as_str()).copied().unwrap_or(0),
            }
        })
        .filter(|space| space.count > 0)
        .collect()
}

/// The filter to draw: a picked Space that no longer has open entries falls
/// back to All, so the list never sits empty behind a stale chip.
pub(crate) fn effective_filter<'a>(filter: Option<&'a str>, counts: &[SpaceCount]) -> Option<&'a str> {
    filter.filter(|space| counts.iter().any(|count| count.space_id == *space))
}

/// A device that hosts Spaces with open entries and is offline.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct OfflineHost {
    pub device_id: String,
    pub name: String,
    pub last_seen: Option<DateTime<Utc>>,
    /// Open entries from the Spaces it hosts.
    pub entries: usize,
}

/// One host device as the banner sees it.
#[derive(Debug, Clone)]
pub(crate) struct HostDevice {
    pub name: String,
    pub online: bool,
    pub last_seen: Option<DateTime<Utc>>,
}

/// The offline hosts behind `counts`, by name. `host_of` maps a Space to its
/// host device id; `device` describes a device (the local device is always
/// online, an unknown one is given the benefit of the doubt by the caller).
pub(crate) fn offline_hosts(
    counts: &[SpaceCount],
    host_of: impl Fn(&str) -> Option<String>,
    device: impl Fn(&str) -> Option<HostDevice>,
) -> Vec<OfflineHost> {
    let mut hosts: Vec<OfflineHost> = Vec::new();
    for count in counts {
        let Some(device_id) = host_of(&count.space_id) else { continue };
        let Some(host) = device(&device_id).filter(|host| !host.online) else { continue };
        match hosts.iter_mut().find(|known| known.device_id == device_id) {
            Some(known) => known.entries += count.count,
            None => hosts.push(OfflineHost {
                device_id,
                name: host.name,
                last_seen: host.last_seen,
                entries: count.count,
            }),
        }
    }
    hosts.sort_by(|a, b| (a.name.to_lowercase(), &a.device_id).cmp(&(b.name.to_lowercase(), &b.device_id)));
    hosts
}

/// The banner line for one offline host.
pub(crate) fn offline_banner(host: &OfflineHost, now: DateTime<Utc>) -> String {
    let seen = host
        .last_seen
        .map(|at| match mast_proto::view::format_time_ago(at, now).as_str() {
            "now" => " (last seen just now)".to_owned(),
            ago => format!(" (last seen {ago} ago)"),
        })
        .unwrap_or_default();
    let entries = match host.entries {
        1 => "1 entry from a Space it hosts may be out of date".to_owned(),
        n => format!("{n} entries from Spaces it hosts may be out of date"),
    };
    format!(
        "{} is offline{seen}. {entries}. Answers you give now are saved and reach it when it reconnects.",
        host.name
    )
}

/// The header's scope note: "All Spaces", or "<Space> · of N in all Spaces".
pub(crate) fn scope_note(filter: Option<&str>, counts: &[SpaceCount]) -> String {
    let total: usize = counts.iter().map(|count| count.count).sum();
    match filter.and_then(|space| counts.iter().find(|count| count.space_id == space)) {
        Some(space) => format!("{} \u{b7} of {total} in all Spaces", space.label),
        None => "All Spaces".to_owned(),
    }
}

/// The kind chip of a row: what the user is asked to do. A due waiting item
/// (a system notice under [`mast_proto::work_outline_user_actions::WAITING_DUE_TEXT_PREFIX`])
/// reads "Due".
pub(crate) fn kind_label(kind: UserActionKind, system: bool, text: &str) -> &'static str {
    if mast_proto::work_outline_user_actions::is_waiting_due_notice(kind, system, text) {
        return "Due";
    }
    match kind {
        UserActionKind::Ask => "Ask",
        UserActionKind::Review => "Review",
        UserActionKind::Approve => "Approve",
        UserActionKind::Choose => "Choose",
        UserActionKind::Handoff => "Ready",
        UserActionKind::Notice => "Notice",
    }
}

#[cfg(test)]
#[path = "manager_needs_tests.rs"]
mod tests;
