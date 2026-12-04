//! Directive routing, engine side (T16; plan
//! `docs/plans/t16-directive-routing.md`, R3, R4, R9, R10).
//!
//! The engine never places a directive on its own. When an upper Manager
//! (one whose project has sub-projects) proposes without a `target` and
//! without `keepHere`, [`hint`] looks for a sub-project the directive is
//! about, first hit wins:
//!
//! 1. an item link (`mast://work-item/<id>`), a full id or an 8-hex short id
//!    in the text or the cited message that resolves to an item below the
//!    Manager's project;
//! 2. the topic's first dotted segment, shared with an in-force directive of
//!    exactly one sub-project.
//!
//! A hit makes the call return `needsRouting`; the Manager calls again with
//! `target` or `keepHere`. (The model hint, step 3, is T16b on T6.)

use std::collections::{BTreeMap, BTreeSet};

use mast_doc::SubtreeItem;
use mast_proto::directives::DirectiveView;

/// The link prefix of a work item.
pub const ITEM_LINK_PREFIX: &str = "mast://work-item/";

/// Where a routing hint came from.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HintSource {
    Link,
    Topic,
}

impl HintSource {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Link => "link",
            Self::Topic => "topic",
        }
    }
}

/// A sub-project (or item) the proposed directive looks to be about.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RoutingHint {
    pub work_item_id: String,
    pub title: String,
    pub reason: String,
    pub source: HintSource,
}

impl RoutingHint {
    pub fn link(&self) -> String {
        format!("{ITEM_LINK_PREFIX}{}", self.work_item_id)
    }
}

fn is_hex(token: &str) -> bool {
    !token.is_empty() && token.bytes().all(|b| b.is_ascii_hexdigit())
}

/// The item references in `text`, in order: the ids of item links, and bare
/// hex tokens of 8 characters (a short id) or 32 (a full id). Lower case.
pub fn item_references(text: &str) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    for raw in text.split(|c: char| !(c.is_ascii_alphanumeric() || c == ':' || c == '/' || c == '-' || c == '_')) {
        let token = raw.strip_prefix(ITEM_LINK_PREFIX).unwrap_or(raw);
        let token = token.trim_matches(|c: char| !c.is_ascii_alphanumeric());
        let id = token.to_ascii_lowercase();
        let linked = raw.starts_with(ITEM_LINK_PREFIX);
        if is_hex(&id) && (linked || id.len() == 8 || id.len() == 32) && !out.contains(&id) {
            out.push(id);
        }
    }
    out
}

/// The item `reference` names among `subtree`: an exact id, else the one
/// item whose id starts with it (an 8-hex short id). `None` when no item or
/// several match.
pub fn resolve_in<'a>(subtree: &'a [SubtreeItem], reference: &str) -> Option<&'a SubtreeItem> {
    let reference = reference.strip_prefix(ITEM_LINK_PREFIX).unwrap_or(reference).trim().to_ascii_lowercase();
    if reference.is_empty() {
        return None;
    }
    if let Some(item) = subtree.iter().find(|i| i.id == reference) {
        return Some(item);
    }
    if reference.len() < 8 {
        return None;
    }
    let mut matches = subtree.iter().filter(|i| i.id.starts_with(&reference));
    let first = matches.next()?;
    matches.next().is_none().then_some(first)
}

/// Where a directive about `item` goes: the item's project when that project
/// is below the Manager's (it is in `subtree`), else the item itself.
fn routed_home<'a>(subtree: &'a [SubtreeItem], item: &'a SubtreeItem) -> &'a SubtreeItem {
    item.project_item_id
        .as_deref()
        .and_then(|project| subtree.iter().find(|i| i.id == project))
        .unwrap_or(item)
}

/// The first segment of a dotted topic slug (`ui-overhaul.colours` →
/// `ui-overhaul`).
fn topic_head(topic: &str) -> &str {
    topic.split('.').next().unwrap_or_default().trim()
}

/// The routing hint for an upper Manager's proposal, or `None`. `subtree`
/// is the Manager's project's items (strictly below it); `texts` are the
/// directive text and the cited message.
pub fn hint(subtree: &[SubtreeItem], views: &[DirectiveView], texts: &[&str], topic: &str) -> Option<RoutingHint> {
    for text in texts {
        for reference in item_references(text) {
            if let Some(item) = resolve_in(subtree, &reference) {
                let home = routed_home(subtree, item);
                let reason = if home.id == item.id {
                    format!("the text names {}", short(&item.id))
                } else {
                    format!("the text names {}, in {}", short(&item.id), home.title)
                };
                return Some(RoutingHint {
                    work_item_id: home.id.clone(),
                    title: home.title.clone(),
                    reason,
                    source: HintSource::Link,
                });
            }
        }
    }
    let head = topic_head(topic);
    if head.is_empty() {
        return None;
    }
    let projects: BTreeMap<&str, &SubtreeItem> =
        subtree.iter().filter(|i| i.is_project).map(|i| (i.id.as_str(), i)).collect();
    let mut hits: BTreeSet<&str> = BTreeSet::new();
    for view in views.iter().filter(|v| v.in_force() && topic_head(&v.topic) == head) {
        if let Some(project) = view.project_item_id.as_deref().and_then(|p| projects.get(p)) {
            hits.insert(project.id.as_str());
        }
    }
    let mut hits = hits.into_iter();
    let only = hits.next()?;
    if hits.next().is_some() {
        return None;
    }
    let project = projects.get(only)?;
    Some(RoutingHint {
        work_item_id: project.id.clone(),
        title: project.title.clone(),
        reason: format!("topic {head}.* is used only in {}", project.title),
        source: HintSource::Topic,
    })
}

/// The first 8 characters of an id.
pub fn short(id: &str) -> &str {
    id.get(..8).unwrap_or(id)
}

#[cfg(test)]
mod tests;
