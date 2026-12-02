//! Resolve the "ignore quota limits" override that covers a chat or launch
//! and describe it for receipts and launch notes. The switches live in
//! [`crate::quota_settings`]; the broker only sees a yes/no.

use chrono::{DateTime, Utc};
use mast_proto::work_outline::WorkOutlineSnapshot;

use crate::quota_settings::{OverrideScope, QuotaOverride, QuotaSettings};

/// `item_id` followed by its ancestors, innermost first.
pub(crate) fn work_item_chain(snapshot: &WorkOutlineSnapshot, item_id: &str) -> Vec<String> {
    let mut chain = Vec::new();
    let mut next = Some(item_id.to_owned());
    while let Some(id) = next {
        if chain.contains(&id) {
            break;
        }
        next = snapshot
            .item(&id)
            .and_then(|item| item.parent_work_item_id.clone());
        chain.push(id);
    }
    chain
}

/// The live item `chat_id` is associated with, plus its ancestors.
pub(crate) fn chat_work_items(snapshot: &WorkOutlineSnapshot, chat_id: &str) -> Vec<String> {
    crate::work_outline_pr_links::assigned_item(snapshot, chat_id)
        .map(|item| work_item_chain(snapshot, item))
        .unwrap_or_default()
}

/// The override covering a chat of `space_id`, reading the work outline only
/// when a work-item override exists in that Space.
pub(crate) fn for_chat(
    settings: &QuotaSettings,
    space_id: &str,
    chat_id: &str,
    snapshot: impl FnOnce() -> WorkOutlineSnapshot,
    now: DateTime<Utc>,
) -> Option<QuotaOverride> {
    if settings.overrides.is_empty() {
        return None;
    }
    let items = if settings.has_work_item_override(space_id) {
        chat_work_items(&snapshot(), chat_id)
    } else {
        Vec::new()
    };
    settings.override_for(space_id, &items, now).cloned()
}

/// "quota limits overridden for <scope>" with the expiry, if any.
pub(crate) fn note(entry: &QuotaOverride, snapshot: Option<&WorkOutlineSnapshot>) -> String {
    let scope = match &entry.scope {
        OverrideScope::Space { .. } => "this Space".to_owned(),
        OverrideScope::WorkItem { work_item_id, .. } => snapshot
            .and_then(|snapshot| snapshot.item(work_item_id))
            .map_or_else(|| "a work item".to_owned(), |item| format!("\"{}\"", item.title)),
    };
    match entry.until {
        Some(until) => format!(
            "Quota limits overridden for {scope} until {}.",
            until.format("%Y-%m-%d %H:%M UTC")
        ),
        None => format!("Quota limits overridden for {scope}."),
    }
}
