//! The Mast Manager (formerly the personal assistant): one user-designated
//! chat per device whose agent tools reach every chat, in every Space. Only
//! the user sets, clears, enables, disables or starts it (IPC RPCs); no agent
//! tool does. The module and wire names keep "personal assistant" so older
//! clients and stored files still work.
//!
//! A scheduled-task run designates its task: every run of that task is the
//! assistant, and the sidebar shows (and opens) the latest one.

use serde::{Deserialize, Serialize};

use crate::Chat;

/// The device's personal assistant designation (device-local; never synced).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct MastManagerDesignation {
    /// The chat the user picked.
    pub chat_id: String,
    pub designated_at_ms: i64,
    /// Set when that chat is a scheduled-task run.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub scheduled_task: Option<MastManagerTask>,
    /// The chats this designation was handed off from, oldest first (at
    /// most [`MastManagerDesignation::CHAIN_CAP`]). History only: a chat in the
    /// chain is not the Mast Manager.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub chain: Vec<String>,
}

/// The scheduled task behind the designation, keyed like
/// [`crate::latest_task_chat_ids`] groups its runs.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct MastManagerTask {
    pub task_id: String,
    pub device_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub space_id: Option<String>,
}

impl MastManagerDesignation {
    /// The most predecessors [`Self::chain`] keeps.
    pub const CHAIN_CAP: usize = 32;

    /// Record a hand-off from `from`: append it to the chain (once), keeping
    /// the newest [`Self::CHAIN_CAP`].
    pub fn push_chain(&mut self, from: &str) {
        self.chain.retain(|id| id != from);
        self.chain.push(from.to_owned());
        let excess = self.chain.len().saturating_sub(Self::CHAIN_CAP);
        self.chain.drain(..excess);
    }

    pub fn for_chat(chat: &Chat, designated_at_ms: i64) -> Self {
        Self {
            chat_id: chat.id.clone(),
            designated_at_ms,
            scheduled_task: chat.scheduled_task_info.as_ref().map(|task| MastManagerTask {
                task_id: task.task_id.clone(),
                device_id: chat.device_id.clone(),
                space_id: chat.space_id.clone(),
            }),
            chain: Vec::new(),
        }
    }

    /// The picked chat, or any run of its scheduled task. A designation made
    /// on an imported run also covers the native task that run was merged
    /// into; `chats` is where that merge is looked up, only when a run of
    /// the same device and Space does not match directly.
    pub fn covers(&self, chat: &Chat, chats: &[Chat]) -> bool {
        self.covers_with(chat, || self.merged_task(chats))
    }

    /// Resolve the imported task once when matching a list of chats.
    pub fn coverage<'a>(&'a self, chats: &'a [Chat]) -> impl Fn(&Chat) -> bool + 'a {
        let merged = self.merged_task(chats);
        move |chat| self.covers_with(chat, || merged)
    }

    fn covers_with<'a>(&self, chat: &Chat, merged: impl FnOnce() -> Option<&'a str>) -> bool {
        if chat.is_background_task_run() {
            return false;
        }
        if chat.id == self.chat_id {
            return true;
        }
        let (Some(task), Some(info)) = (&self.scheduled_task, &chat.scheduled_task_info) else {
            return false;
        };
        if chat.device_id != task.device_id || chat.space_id != task.space_id {
            return false;
        }
        info.task_id == task.task_id
            || info.legacy_task_id.as_ref() == Some(&task.task_id)
            || merged() == Some(info.task_id.as_str())
    }

    /// The native task id a designated imported task was merged into.
    fn merged_task<'a>(&self, chats: &'a [Chat]) -> Option<&'a str> {
        let task = self.scheduled_task.as_ref()?;
        chats.iter().find_map(|c| {
            let info = c.scheduled_task_info.as_ref()?;
            (info.legacy_task_id.as_ref() == Some(&task.task_id)
                && c.device_id == task.device_id
                && c.space_id == task.space_id)
                .then_some(info.task_id.as_str())
        })
    }

    /// The chat the sidebar shows: the task's latest unarchived run, else the
    /// picked chat.
    pub fn current<'a>(&self, chats: &'a [Chat]) -> Option<&'a Chat> {
        if self.scheduled_task.is_some() {
            let covers = self.coverage(chats);
            if let Some(latest) = chats
                .iter()
                .filter(|c| {
                    !c.archived
                        && c.scheduled_task_info.is_some()
                        && covers(c)
                })
                .max_by(|a, b| crate::task_chat_order(a).cmp(&crate::task_chat_order(b)))
            {
                return Some(latest);
            }
        }
        chats
            .iter()
            .find(|c| c.id == self.chat_id && !c.is_background_task_run())
    }
}

/// Reply of the Mast Manager RPCs (`GetMastManager`, `SetMastManager`,
/// `ClearMastManager`, `SetMastManagerEnabled`, `StartMastManager`) and
/// their `*MastManagerDesignation` aliases.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct MastManagerReply {
    /// The designation, when it resolves to an unarchived chat. Absent when
    /// there is none, when it is disabled (parked), or when its chat is
    /// archived or gone: the UI then offers Start.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub assistant: Option<MastManagerDesignation>,
    /// Whether the Mast Manager is turned on for this device. An engine that
    /// predates it omits the field; read that as "on when designated".
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub enabled: Option<bool>,
}

/// Params of `SetMastManagerEnabled`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SetMastManagerEnabledParams {
    pub enabled: bool,
}

/// Params of `StartMastManager`. A retry with the same key returns the same
/// chat.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct StartMastManagerParams {
    pub idempotency_key: String,
}

#[cfg(test)]
mod tests {
    use super::*;

    fn run(id: &str, task: &str, created_at: i64, space: &str) -> Chat {
        serde_json::from_value(serde_json::json!({
            "id": id, "deviceId": "d1", "title": id, "archived": false, "spaceId": space,
            "createdAt": "2026-11-01T00:00:00Z",
            "scheduledTaskInfo": {
                "taskId": task, "taskName": "Briefing", "runId": id,
                "sessionCreatedAt": created_at
            }
        }))
        .unwrap()
    }

    #[test]
    fn a_scheduled_run_designates_its_task_and_resolves_to_the_latest_run() {
        let chats = vec![
            run("old", "t1", 1, "s1"),
            run("new", "t1", 3, "s1"),
            run("other-task", "t2", 5, "s1"),
            run("other-space", "t1", 9, "s2"),
        ];
        let assistant = MastManagerDesignation::for_chat(&chats[0], 0);
        assert!(assistant.covers(&chats[1], &chats));
        assert!(!assistant.covers(&chats[2], &chats));
        assert!(!assistant.covers(&chats[3], &chats));
        assert_eq!(assistant.current(&chats).map(|c| c.id.as_str()), Some("new"));
    }

    #[test]
    fn a_designation_on_an_imported_run_follows_its_merged_native_task() {
        let mut merged = run("imported", "native", 1, "s1");
        merged.scheduled_task_info.as_mut().unwrap().legacy_task_id = Some("legacy".into());
        let chats = vec![
            merged,
            run("native-run", "native", 4, "s1"),
            run("other-space", "native", 9, "s2"),
        ];
        let mut assistant = MastManagerDesignation::for_chat(&chats[0], 0);
        assistant.scheduled_task.as_mut().unwrap().task_id = "legacy".into();
        assert!(assistant.covers(&chats[0], &chats));
        assert!(assistant.covers(&chats[1], &chats), "a native run of the merged task");
        assert!(!assistant.covers(&chats[2], &chats));
        assert!(!assistant.covers(&chats[1], &[]), "without the merge in view");
        assert_eq!(assistant.current(&chats).map(|c| c.id.as_str()), Some("native-run"));
    }

    #[test]
    fn a_scheduled_assistant_only_covers_interactive_runs() {
        let mut background = run("background", "t1", 3, "s1");
        background.scheduled_task_info.as_mut().unwrap().output =
            crate::ScheduledTaskOutput::Background;
        let chats = [
            run("picked", "t1", 1, "s1"),
            run("interactive", "t1", 2, "s1"),
            background,
        ];
        let assistant = MastManagerDesignation::for_chat(&chats[0], 0);
        assert!(!assistant.covers(&chats[2], &chats));
        assert_eq!(
            assistant.current(&chats).map(|c| c.id.as_str()),
            Some("interactive")
        );
    }

    #[test]
    fn an_ordinary_chat_covers_only_itself() {
        let mut plain = run("plain", "t1", 1, "s1");
        plain.scheduled_task_info = None;
        let chats = vec![plain, run("run", "t1", 2, "s1")];
        let assistant = MastManagerDesignation::for_chat(&chats[0], 0);
        assert!(!assistant.covers(&chats[1], &chats));
        assert_eq!(assistant.current(&chats).map(|c| c.id.as_str()), Some("plain"));
    }

    #[test]
    fn a_saved_designation_without_a_task_still_loads() {
        let saved: MastManagerDesignation =
            serde_json::from_str(r#"{"chatId":"c1","designatedAtMs":5}"#).unwrap();
        assert_eq!(saved.scheduled_task, None);
        assert!(saved.chain.is_empty());
    }

    #[test]
    fn the_chain_dedupes_and_keeps_the_newest_32() {
        let mut assistant: MastManagerDesignation =
            serde_json::from_str(r#"{"chatId":"c1","designatedAtMs":5}"#).unwrap();
        for n in 0..40 {
            assistant.push_chain(&format!("c{n}"));
        }
        assistant.push_chain("c20");
        assert_eq!(assistant.chain.len(), MastManagerDesignation::CHAIN_CAP);
        assert_eq!(assistant.chain.last().map(String::as_str), Some("c20"));
        assert_eq!(assistant.chain.iter().filter(|id| *id == "c20").count(), 1);
        assert!(!assistant.chain.contains(&"c7".to_owned()));
    }
}
