//! What the work item page (R12, page 03) shows beyond its sections: the
//! rows of the Chats and Items tables, the header facts and the glance rail.
//! GUI-free, so the rules are unit tested.
use mast_proto::{
    ChatIndicator, StandingRoleKind, WorkItemEffectiveStatus, WorkItemView, WorkOutlineSnapshot,
};

use super::model::OutlineChat;

/// One row of the Chats table.
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct ChatRowFacts {
    pub chat_id: String,
    pub title: String,
    /// The item the chat belongs to: `None` for this item, else a child's title.
    pub item_title: Option<String>,
    /// `None` when the chat is missing from the chat list.
    pub status: Option<ChatIndicator>,
    pub model: Option<String>,
    pub branch: Option<String>,
    pub activity: i64,
    /// Associated with this item itself, so it can be disassociated here.
    pub own: bool,
}

/// The Chats table: this item's chats in their order, then the live chats of
/// its descendants, newest activity first.
pub(crate) fn chat_rows(
    item: &WorkItemView,
    snapshot: &WorkOutlineSnapshot,
    chats: &[OutlineChat],
) -> Vec<ChatRowFacts> {
    let facts = |chat_id: &str, item_title: Option<String>, own: bool| {
        let chat = chats.iter().find(|chat| chat.id == chat_id);
        ChatRowFacts {
            chat_id: chat_id.to_owned(),
            title: chat.map_or_else(
                || format!("Missing chat · {chat_id}"),
                |chat| chat.title.clone(),
            ),
            item_title,
            status: chat.map(|chat| chat.status),
            model: chat.and_then(|chat| chat.harness.clone()),
            branch: chat.and_then(|chat| chat.branch.clone()),
            activity: chat.map_or(0, |chat| chat.activity),
            own,
        }
    };
    let mut rows: Vec<ChatRowFacts> = item
        .chat_ids
        .iter()
        .map(|id| facts(id, None, true))
        .collect();
    let mut nested = Vec::new();
    let mut stack: Vec<&str> = item.child_ids.iter().map(String::as_str).collect();
    while let Some(id) = stack.pop() {
        let Some(child) = snapshot.item(id) else {
            continue;
        };
        if child.archived_at.is_some() {
            continue;
        }
        stack.extend(child.child_ids.iter().map(String::as_str));
        for chat_id in &child.chat_ids {
            let live = chats
                .iter()
                .any(|chat| &chat.id == chat_id && !chat.archived);
            if live
                && !rows
                    .iter()
                    .chain(&nested)
                    .any(|row: &ChatRowFacts| &row.chat_id == chat_id)
            {
                nested.push(facts(chat_id, Some(child.title.clone()), false));
            }
        }
    }
    nested.sort_by(|a, b| {
        b.activity
            .cmp(&a.activity)
            .then_with(|| a.chat_id.cmp(&b.chat_id))
    });
    rows.extend(nested);
    rows
}

/// Counts for the Chats header chips and the item header.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub(crate) struct ChatCounts {
    pub working: usize,
    pub needs_you: usize,
    pub total: usize,
}

pub(crate) fn chat_counts(rows: &[ChatRowFacts]) -> ChatCounts {
    ChatCounts {
        working: rows
            .iter()
            .filter(|row| row.status == Some(ChatIndicator::Working))
            .count(),
        needs_you: rows
            .iter()
            .filter(|row| row.status == Some(ChatIndicator::AwaitingInput))
            .count(),
        total: rows.len(),
    }
}

/// One row of the Items table.
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct ItemRowFacts {
    pub item_id: String,
    pub title: String,
    pub status: WorkItemEffectiveStatus,
    pub waiting_until: Option<i64>,
    pub chats: ChatCounts,
    pub needs_you: u32,
    pub updated_at: i64,
    /// The title of the child's Lead chat, when it has one.
    pub lead: Option<String>,
}

/// The item's live immediate children, in outline order.
pub(crate) fn child_rows(
    item: &WorkItemView,
    snapshot: &WorkOutlineSnapshot,
    chats: &[OutlineChat],
) -> Vec<ItemRowFacts> {
    item.child_ids
        .iter()
        .filter_map(|id| snapshot.item(id))
        .filter(|child| child.archived_at.is_none())
        .map(|child| {
            let rows: Vec<ChatRowFacts> = child
                .chat_ids
                .iter()
                .filter_map(|id| chats.iter().find(|chat| &chat.id == id))
                .map(|chat| ChatRowFacts {
                    chat_id: chat.id.clone(),
                    title: chat.title.clone(),
                    item_title: None,
                    status: Some(chat.status),
                    model: None,
                    branch: None,
                    activity: chat.activity,
                    own: true,
                })
                .collect();
            ItemRowFacts {
                item_id: child.id.clone(),
                title: child.title.clone(),
                status: child.effective_status,
                waiting_until: child.waiting_until,
                chats: chat_counts(&rows),
                needs_you: child
                    .rollup
                    .subtree_unresolved_user_action_count
                    .max(child.rollup.unresolved_user_action_count),
                updated_at: child.updated_at,
                lead: role_holder(snapshot, StandingRoleKind::Lead, &child.id, chats)
                    .map(|lead| lead.title),
            }
        })
        .collect()
}

/// Summary chips over the Items table: (done, active, waiting) children.
pub(crate) fn child_status_counts(rows: &[ItemRowFacts]) -> (usize, usize, usize) {
    rows.iter().fold((0, 0, 0), |(done, active, waiting), row| {
        if row.waiting_until.is_some() {
            (done, active, waiting + 1)
        } else {
            match row.status {
                WorkItemEffectiveStatus::Completed => (done + 1, active, waiting),
                WorkItemEffectiveStatus::Pending => (done, active, waiting),
                _ => (done, active + 1, waiting),
            }
        }
    })
}

/// The nearest project at or above `item_id`.
pub(crate) fn project_of<'a>(
    snapshot: &'a WorkOutlineSnapshot,
    item_id: &str,
) -> Option<&'a WorkItemView> {
    let mut next = snapshot.item(item_id);
    while let Some(item) = next {
        if item.is_project {
            return Some(item);
        }
        next = item
            .parent_work_item_id
            .as_deref()
            .and_then(|id| snapshot.item(id));
    }
    None
}

/// A role chat (a Manager or a Lead): its id and title.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct ManagerFact {
    pub chat_id: String,
    pub title: String,
}

fn role_holder(
    snapshot: &WorkOutlineSnapshot,
    kind: StandingRoleKind,
    item_id: &str,
    chats: &[OutlineChat],
) -> Option<ManagerFact> {
    let chat_id = snapshot
        .standing_role(kind, item_id)?
        .current_chat_id
        .clone()?;
    let fallback = if kind == StandingRoleKind::Lead {
        "Lead"
    } else {
        "Manager"
    };
    let title = chats
        .iter()
        .find(|chat| chat.id == chat_id)
        .map(|chat| chat.title.clone())
        .filter(|title| !title.trim().is_empty())
        .unwrap_or_else(|| fallback.to_owned());
    Some(ManagerFact { chat_id, title })
}

fn manager_of_project(
    snapshot: &WorkOutlineSnapshot,
    project_id: &str,
    chats: &[OutlineChat],
) -> Option<ManagerFact> {
    role_holder(snapshot, StandingRoleKind::Manager, project_id, chats)
}

/// The Manager of the project the item is in, if it has one.
pub(crate) fn manager_of(
    snapshot: &WorkOutlineSnapshot,
    item_id: &str,
    chats: &[OutlineChat],
) -> Option<ManagerFact> {
    manager_of_project(snapshot, &project_of(snapshot, item_id)?.id, chats)
}

/// The Manager the item's Manager reports to: the Manager of the next project up.
pub(crate) fn reports_to(
    snapshot: &WorkOutlineSnapshot,
    item_id: &str,
    chats: &[OutlineChat],
) -> Option<ManagerFact> {
    let project = project_of(snapshot, item_id)?;
    let parent = project_of(snapshot, project.parent_work_item_id.as_deref()?)?;
    manager_of_project(snapshot, &parent.id, chats)
}

/// The branch the item's work lands on: the branch of its Manager's chat when
/// it has one, else of its own most recently active chat with a branch.
pub(crate) fn item_branch(
    rows: &[ChatRowFacts],
    manager: Option<&ManagerFact>,
    chats: &[OutlineChat],
) -> Option<String> {
    let manager_branch = manager
        .and_then(|manager| chats.iter().find(|chat| chat.id == manager.chat_id))
        .and_then(|chat| chat.branch.clone());
    manager_branch.or_else(|| {
        rows.iter()
            .filter(|row| row.own && row.branch.is_some())
            .max_by_key(|row| row.activity)
            .and_then(|row| row.branch.clone())
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::work_outline::store::fixture_item;
    use mast_proto::{StandingRole, StandingRoleState, WorkItemStatus};

    fn item(id: &str, parent: Option<&str>, children: &[&str], chats: &[&str]) -> WorkItemView {
        fixture_item(
            id,
            "s",
            parent,
            "a",
            &format!("Item {id}"),
            WorkItemStatus::Pending,
            children,
            chats,
        )
    }

    fn chat(id: &str, status: ChatIndicator, activity: i64, branch: Option<&str>) -> OutlineChat {
        OutlineChat {
            id: id.into(),
            space_id: Some("s".into()),
            parent_chat_id: None,
            title: format!("Chat {id}"),
            status,
            archived: false,
            stale: false,
            branch: branch.map(Into::into),
            harness: Some("sonnet-5-5".into()),
            pr_number: None,
            visible: true,
            activity,
            tool_failures: None,
            launch_role: None,
        }
    }

    fn snapshot(items: Vec<WorkItemView>) -> WorkOutlineSnapshot {
        WorkOutlineSnapshot {
            items,
            ..WorkOutlineSnapshot::default()
        }
    }

    #[test]
    fn chats_table_lists_own_chats_then_descendants_newest_first() {
        let root = item("p", None, &["a"], &["own"]);
        let snap = snapshot(vec![
            root.clone(),
            item("a", Some("p"), &["b"], &["old"]),
            item("b", Some("a"), &[], &["new"]),
        ]);
        let chats = vec![
            chat("own", ChatIndicator::Working, 1, Some("work/own")),
            chat("old", ChatIndicator::AwaitingInput, 2, None),
            chat("new", ChatIndicator::Idle, 9, None),
        ];
        let rows = chat_rows(&root, &snap, &chats);
        let ids: Vec<&str> = rows.iter().map(|row| row.chat_id.as_str()).collect();
        assert_eq!(ids, ["own", "new", "old"]);
        assert!(rows[0].own && rows[0].item_title.is_none());
        assert_eq!(rows[1].item_title.as_deref(), Some("Item b"));
        assert!(!rows[1].own);
        assert_eq!(
            chat_counts(&rows),
            ChatCounts {
                working: 1,
                needs_you: 1,
                total: 3
            }
        );
    }

    #[test]
    fn a_missing_own_chat_keeps_its_row_and_archived_descendants_are_left_out() {
        let root = item("p", None, &["a"], &["gone"]);
        let mut archived = item("a", Some("p"), &[], &["x"]);
        archived.archived_at = Some(1);
        let snap = snapshot(vec![root.clone(), archived]);
        let rows = chat_rows(&root, &snap, &[chat("x", ChatIndicator::Working, 1, None)]);
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].title, "Missing chat · gone");
        assert_eq!(rows[0].status, None);
    }

    #[test]
    fn items_table_counts_chats_and_status() {
        let root = item("p", None, &["a", "b"], &[]);
        let mut a = item("a", Some("p"), &[], &["w", "q"]);
        a.effective_status = WorkItemEffectiveStatus::Active;
        a.rollup.unresolved_user_action_count = 1;
        let mut b = item("b", Some("p"), &[], &[]);
        b.waiting_until = Some(5);
        let snap = snapshot(vec![root.clone(), a, b]);
        let chats = vec![
            chat("w", ChatIndicator::Working, 1, None),
            chat("q", ChatIndicator::AwaitingInput, 1, None),
        ];
        let rows = child_rows(&root, &snap, &chats);
        assert_eq!(
            rows[0].chats,
            ChatCounts {
                working: 1,
                needs_you: 1,
                total: 2
            }
        );
        assert_eq!(rows[0].needs_you, 1);
        assert_eq!(child_status_counts(&rows), (0, 1, 1));
    }

    #[test]
    fn manager_and_branch_come_from_the_nearest_project() {
        let mut outer = item("o", None, &["p"], &[]);
        outer.is_project = true;
        let mut project = item("p", Some("o"), &["c"], &[]);
        project.is_project = true;
        let child = item("c", Some("p"), &[], &["w"]);
        let mut snap = snapshot(vec![outer, project, child.clone()]);
        let role = |scope: &str, chat: &str| StandingRole {
            id: mast_proto::standing_role_id(StandingRoleKind::Manager, scope),
            role: StandingRoleKind::Manager,
            scope_item_id: scope.into(),
            current_chat_id: Some(chat.into()),
            chain: vec![chat.into()],
            fallback_chain: Vec::new(),
            state: StandingRoleState::Idle,
            worker_model: None,
            read_only: None,
            disabled_at_ms: None,
        };
        snap.standing_roles = vec![role("p", "m"), role("o", "top")];
        let chats = vec![
            chat("m", ChatIndicator::Working, 1, Some("work/feature")),
            chat("top", ChatIndicator::Idle, 1, None),
            chat("w", ChatIndicator::Working, 5, Some("work/w")),
        ];
        let manager = manager_of(&snap, "c", &chats).expect("manager");
        assert_eq!(manager.title, "Chat m");
        assert_eq!(
            reports_to(&snap, "c", &chats).map(|m| m.chat_id),
            Some("top".into())
        );
        let rows = chat_rows(&child, &snap, &chats);
        assert_eq!(
            item_branch(&rows, Some(&manager), &chats).as_deref(),
            Some("work/feature")
        );
        assert_eq!(item_branch(&rows, None, &chats).as_deref(), Some("work/w"));
    }
}
