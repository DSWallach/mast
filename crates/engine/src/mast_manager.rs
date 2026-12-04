//! The device's Mast Manager: the device-local designation store, in
//! `mast-manager.json` (see [`store_path`]). Never synced.
//!
//! User RPCs set, clear, enable, disable or start it, and a hand-off can move
//! it. Authenticate re-reads it on every agent call, so a clear or a disable
//! takes effect at the next call.
//!
//! `enabled` is tri-state. `None` is a file from before the switch: the
//! Mast Manager is on when there is a designation and off without one.
//! `Some(_)` is the user's choice. Turning it off parks the designation in
//! `parked` and leaves `roles` null, so an older binary sees no designation.
//!
//! A file that exists but cannot be read leaves the store off in memory, and
//! nothing but a user change writes over it (see [`HandoffRoleFile`]).

use crate::handoff_role_file::HandoffRoleFile;
use std::collections::HashSet;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::Mutex;

use mast_proto::{Chat, MastManagerDesignation};
use serde::{Deserialize, Serialize};

#[derive(Clone, Debug, PartialEq, Eq, Deserialize, Serialize)]
pub(crate) struct StoredAssistant {
    #[serde(flatten)]
    assistant: MastManagerDesignation,
    #[serde(default)]
    revision: Option<String>,
}

impl StoredAssistant {
    fn new(chat: &Chat) -> Self {
        Self {
            assistant: MastManagerDesignation::for_chat(chat, chrono::Utc::now().timestamp_millis()),
            revision: Some(crate::new_id()),
        }
    }
}

/// A `StartMastManager` between its journal write and its designation. The
/// chat id is derived from the key, so a retry or the startup reconcile
/// reaches the same chat.
#[derive(Clone, Debug, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct PendingStart {
    key: String,
    observed_generation: String,
    chat_id: String,
}

/// The file. `roles`, `completedHandoffs` and `generation` are what older
/// binaries read; they ignore the rest.
#[derive(Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
struct Snapshot {
    roles: Option<StoredAssistant>,
    completed_handoffs: HashSet<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    generation: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    enabled: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    parked: Option<StoredAssistant>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pending_start: Option<PendingStart>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    superseded_starts: Vec<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    retired_starts: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    last_start: Option<String>,
}

/// How many superseded start chats the file remembers.
const SUPERSEDED_STARTS_KEPT: usize = 32;

#[derive(Default)]
struct State {
    /// The live designation. Always `None` while turned off.
    current: Option<StoredAssistant>,
    /// The designation kept while turned off.
    parked: Option<StoredAssistant>,
    enabled: Option<bool>,
    pending_start: Option<PendingStart>,
    /// Chats of starts a change overtook that are still to be archived,
    /// newest last. Archiving one, or designating it, takes it off.
    superseded_starts: Vec<String>,
    /// Chats of starts a same-key retry may never designate again: every
    /// superseded start, and a finished start a user change moved past.
    /// Never archived from here.
    retired_starts: Vec<String>,
    /// The chat the last finished start designated, until a user change.
    last_start: Option<String>,
    generation: String,
    store: HandoffRoleFile,
}

impl State {
    fn is_enabled(&self) -> bool {
        !self.store.load_failed() && self.enabled.unwrap_or(self.current.is_some())
    }

    /// `chat_id` is the chat of the live or the parked designation.
    fn designates(&self, chat_id: &str) -> bool {
        [&self.current, &self.parked].into_iter().flatten().any(|entry| entry.assistant.chat_id == chat_id)
    }

    /// Off by the user's choice, or because the file could not be read.
    fn is_disabled(&self) -> bool {
        self.store.load_failed() || self.enabled == Some(false)
    }

    fn snapshot(&self) -> Snapshot {
        Snapshot {
            roles: self.current.clone(),
            completed_handoffs: self.store.completed().clone(),
            generation: Some(self.generation.clone()),
            enabled: self.enabled,
            parked: self.parked.clone(),
            pending_start: self.pending_start.clone(),
            superseded_starts: self.superseded_starts.clone(),
            retired_starts: self.retired_starts.clone(),
            last_start: self.last_start.clone(),
        }
    }

    /// Mark `chat_id`'s start superseded: to archive, and refused on retry.
    fn supersede(&mut self, chat_id: &str) {
        self.superseded_starts = with_superseded(&self.superseded_starts, chat_id);
        self.retired_starts = with_superseded(&self.retired_starts, chat_id);
    }

    /// A designated chat is never archived as a superseded start.
    fn unlist_designated(&mut self) {
        let designated: Vec<String> =
            [&self.current, &self.parked].into_iter().flatten().map(|entry| entry.assistant.chat_id.clone()).collect();
        self.superseded_starts.retain(|id| !designated.contains(id));
    }

    /// Drop a journal the generation or the switch has moved past, and
    /// remember its chat as superseded. Returns the dropped start.
    fn drop_stale_start(&mut self) -> Option<PendingStart> {
        let stale = self.pending_start.as_ref().is_some_and(|pending| {
            pending.observed_generation != self.generation || self.is_disabled()
        });
        if !stale {
            return None;
        }
        let dropped = self.pending_start.take();
        if let Some(pending) = &dropped {
            self.supersede(&pending.chat_id);
        }
        if let Err(error) = self.save() {
            tracing::warn!(%error, "could not drop a stale Mast Manager start");
        }
        dropped
    }

    /// An automatic save: a no-op while the file could not be read.
    fn save(&self) -> io::Result<()> {
        self.store.write(&self.snapshot())
    }

    /// A save the user asked for: backs up an unreadable file first.
    fn save_user(&mut self) -> io::Result<()> {
        let snapshot = self.snapshot();
        self.store.write_user(&snapshot)
    }

    /// A user change: save the new designation, parked one and switch with a
    /// new generation and no pending start, then adopt them. The pending
    /// start, and a finished one whose chat is no longer the live
    /// designation, are superseded; a chat the change designates is not
    /// archived. A failed save changes nothing in memory, so it leaves no
    /// authority behind.
    fn commit_user(
        &mut self,
        current: Option<StoredAssistant>,
        parked: Option<StoredAssistant>,
        enabled: Option<bool>,
    ) -> io::Result<()> {
        let mut next = State {
            current,
            parked,
            enabled,
            pending_start: None,
            superseded_starts: self.superseded_starts.clone(),
            retired_starts: self.retired_starts.clone(),
            last_start: self.last_start.clone(),
            generation: crate::new_id(),
            store: HandoffRoleFile::default(),
        };
        if let Some(pending) = &self.pending_start {
            next.supersede(&pending.chat_id);
        }
        if let Some(started) = next.last_start.take() {
            if next.current.as_ref().is_some_and(|entry| entry.assistant.chat_id == started) {
                next.last_start = Some(started);
            } else {
                next.retired_starts = with_superseded(&next.retired_starts, &started);
            }
        }
        next.unlist_designated();
        let mut snapshot = next.snapshot();
        snapshot.completed_handoffs = self.store.completed().clone();
        self.store.write_user(&snapshot)?;
        next.store = std::mem::take(&mut self.store);
        *self = next;
        Ok(())
    }
}

/// Why `StartMastManager` was refused.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum StartRefusal {
    /// Turned off (or the file could not be read).
    Disabled,
    /// Never turned on, and nothing designated.
    NotEnabled,
    /// The designation has an unarchived chat on some device.
    AlreadyDesignated,
    /// Another Start with a different key has not finished.
    InProgress,
    /// A user change landed between the journal and the designation.
    Superseded,
    /// A same-key retry whose chat is archived or gone: its id cannot be
    /// made again, so Start needs a new key.
    StartChatArchived,
    Io(String),
}

impl std::fmt::Display for StartRefusal {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Disabled => f.write_str("MastManagerDisabled: turn the Mast Manager on first"),
            Self::NotEnabled => f.write_str("MastManagerNotEnabled: turn the Mast Manager on first"),
            Self::AlreadyDesignated => f.write_str("MastManagerDesignated: the Mast Manager already has a chat"),
            Self::InProgress => f.write_str("StartInProgress: another Mast Manager start has not finished"),
            Self::Superseded => f.write_str("StartSuperseded: the Mast Manager changed while this start ran"),
            Self::StartChatArchived => f.write_str("StartChatArchived: this start's chat is archived or gone; start again with a new key"),
            Self::Io(error) => write!(f, "could not save the Mast Manager: {error}"),
        }
    }
}

impl From<io::Error> for StartRefusal {
    fn from(error: io::Error) -> Self {
        Self::Io(error.to_string())
    }
}

/// The store's file name in the data dir.
pub const STORE_FILE: &str = "mast-manager.json";
/// Its old name, from when the role was the personal assistant.
const LEGACY_STORE_FILE: &str = "personal-assistant.json";

/// The store file in `data_dir`. A file under the old name (and its
/// `.corrupt` sidecar) is moved to the new name once, so the designation
/// survives the upgrade. When both exist, the new file wins and the old one
/// is removed. There is no way back: an older binary no longer finds it.
pub fn store_path(data_dir: &Path) -> PathBuf {
    for suffix in ["", ".corrupt"] {
        let old = data_dir.join(format!("{LEGACY_STORE_FILE}{suffix}"));
        if !old.exists() {
            continue;
        }
        let new = data_dir.join(format!("{STORE_FILE}{suffix}"));
        let moved = if new.exists() { std::fs::remove_file(&old) } else { std::fs::rename(&old, &new) };
        if let Err(error) = moved {
            tracing::warn!(%error, path = %old.display(), "could not move the old Mast Manager store file");
        }
    }
    data_dir.join(STORE_FILE)
}

/// What [`MastManagerStore::begin_start`] decided.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum StartPlan {
    /// Create this chat (it may exist already), then
    /// [`MastManagerStore::finish_start`].
    Create(String),
    /// A same-key retry of a start that already finished.
    Done(String),
}

#[derive(Default)]
pub struct MastManagerStore {
    state: Mutex<State>,
    /// Chats known to have had the Mast Manager's role text (a memo: the
    /// chat's own history is the record, so a restart only re-reads it).
    role_text_seen: Mutex<HashSet<String>>,
    /// Runs once in [`Self::archive_superseded_starts`], after a chat was
    /// found archived and before the pass re-checks the designation (see
    /// [`Self::test_after_archive`]).
    #[cfg(debug_assertions)]
    test_after_archive: Mutex<Option<AfterArchive>>,
}

/// A one-shot test hook run with the store mid-pass.
#[cfg(debug_assertions)]
type AfterArchive = Box<dyn FnOnce(&MastManagerStore) + Send>;

fn lock<T>(m: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}

impl MastManagerStore {
    /// Test-only: run `hook` once in the next archive pass, between archiving
    /// a superseded start's chat and re-checking its designation, so a test
    /// can land a concurrent Set there.
    #[cfg(debug_assertions)]
    pub fn test_after_archive(&self, hook: impl FnOnce(&MastManagerStore) + Send + 'static) {
        *lock(&self.test_after_archive) = Some(Box::new(hook));
    }

    /// Whether `chat_id` is memoized as having had the role text.
    pub fn role_text_seen(&self, chat_id: &str) -> bool {
        lock(&self.role_text_seen).contains(chat_id)
    }

    /// Remember that `chat_id` has had the role text.
    pub fn mark_role_text_seen(&self, chat_id: &str) {
        lock(&self.role_text_seen).insert(chat_id.to_owned());
    }

    /// Persist at `path` (device-local) and load the saved designation.
    /// Loading never writes: an old file stays as it is until a change.
    pub fn set_store(&self, path: PathBuf) {
        let mut state = lock(&self.state);
        let store = std::mem::take(&mut state.store);
        *state = State { store, ..State::default() };
        let Ok(Some(bytes)) = state.store.read(path) else {
            return;
        };
        if let Ok(saved) = serde_json::from_slice::<Snapshot>(&bytes) {
            state.store.set_completed(saved.completed_handoffs);
            state.current = saved.roles;
            state.parked = saved.parked;
            state.enabled = saved.enabled;
            state.pending_start = saved.pending_start;
            state.superseded_starts = saved.superseded_starts;
            state.retired_starts = saved.retired_starts;
            state.last_start = saved.last_start;
            state.generation = saved.generation.unwrap_or_default();
            if state.enabled == Some(false)
                && let Some(current) = state.current.take()
            {
                state.parked.get_or_insert(current);
            }
        } else if let Ok(saved) = serde_json::from_slice::<Option<StoredAssistant>>(&bytes) {
            // The earliest files hold just the designation.
            state.current = saved;
        } else {
            state.store.mark_load_failed();
        }
    }

    /// Persist the empty designation's generation before recording a launch.
    /// A later user set or clear invalidates this observation, even if the
    /// designation is empty again when recovery runs. `None` while there is
    /// a designation or while the Mast Manager is turned off: the launch
    /// then goes ahead as an ordinary chat.
    pub(crate) fn observe_empty_generation(&self) -> io::Result<Option<String>> {
        let mut state = lock(&self.state);
        if state.current.is_some() || state.is_disabled() { return Ok(None); }
        if state.generation.is_empty() { state.generation = crate::new_id(); }
        state.save()?;
        Ok(Some(state.generation.clone()))
    }

    pub(crate) fn set_if_empty_generation(&self, chat: &Chat, observed: &str) -> io::Result<bool> {
        let mut state = lock(&self.state);
        if state.current.is_some() { return Ok(false); }
        Self::set_if_generation_locked(&mut state, chat, observed)
    }

    /// Designate `chat` only if nothing changed the store since `observed`
    /// was read. A user set, clear, enable or disable in between wins.
    fn set_if_generation_locked(state: &mut State, chat: &Chat, observed: &str) -> io::Result<bool> {
        if state.is_disabled() || state.generation != observed { return Ok(false); }
        let mut snapshot = state.snapshot();
        let generation = crate::new_id();
        snapshot.roles = Some(StoredAssistant::new(chat));
        snapshot.parked = None;
        snapshot.enabled = Some(true);
        snapshot.generation = Some(generation.clone());
        snapshot.superseded_starts.retain(|id| *id != chat.id);
        state.store.write(&snapshot)?;
        state.current = snapshot.roles;
        state.parked = None;
        state.enabled = Some(true);
        state.generation = generation;
        state.superseded_starts = snapshot.superseded_starts;
        Ok(true)
    }

    /// Designate `chat` (and its scheduled task, if it is a run), replacing
    /// any previous one, a parked one included, and turn the Mast Manager on.
    pub fn set(&self, chat: &Chat) -> io::Result<MastManagerDesignation> {
        let stored = StoredAssistant::new(chat);
        let assistant = stored.assistant.clone();
        lock(&self.state).commit_user(Some(stored), None, Some(true))?;
        Ok(assistant)
    }

    /// Clear the designation. Turned off, that is the parked one, and the
    /// Mast Manager stays off. Otherwise it stays on, with no chat.
    pub fn clear(&self) -> io::Result<()> {
        let mut state = lock(&self.state);
        let (mut current, mut parked, mut enabled) = (state.current.clone(), state.parked.clone(), state.enabled);
        if enabled == Some(false) {
            parked = None;
        } else if state.is_enabled() {
            current = None;
            enabled = Some(true);
        }
        state.commit_user(current, parked, enabled)
    }

    /// Turn the Mast Manager on or off. Off parks the designation; on brings
    /// it back with its chain. Either way the generation moves, so a pending
    /// launch or start that observed the old state does not designate.
    pub fn set_enabled(&self, enabled: bool) -> io::Result<()> {
        let mut state = lock(&self.state);
        let (mut current, mut parked) = (state.current.clone(), state.parked.clone());
        if enabled {
            if state.enabled == Some(false) && current.is_none() {
                current = parked.take();
            }
            parked = None;
        } else if let Some(live) = current.take() {
            parked = Some(live);
        }
        state.commit_user(current, parked, Some(enabled))
    }

    /// Whether the Mast Manager is on for this device.
    pub fn is_enabled(&self) -> bool {
        lock(&self.state).is_enabled()
    }

    /// Plan a `StartMastManager` with `key`: refuse it, or journal it and
    /// name the chat to create. `chats` is every chat this device knows, on
    /// every device: a designation with an unarchived chat anywhere refuses.
    pub fn begin_start(&self, key: &str, device_id: &str, chats: &[Chat]) -> Result<StartPlan, StartRefusal> {
        let chat_id = start_chat_id(device_id, key);
        let mut state = lock(&self.state);
        // A journal a user change or the switch has moved past (its chat was
        // never created, or never designated) no longer holds Start back.
        // Its chat is remembered as superseded.
        state.drop_stale_start();
        if let Some(pending) = &state.pending_start {
            return if pending.key == key {
                Ok(StartPlan::Create(pending.chat_id.clone()))
            } else {
                Err(StartRefusal::InProgress)
            };
        }
        let live = |id: &str| chats.iter().any(|chat| chat.id == id && !chat.archived);
        if state.current.as_ref().is_some_and(|entry| entry.assistant.chat_id == chat_id) {
            return if live(&chat_id) { Ok(StartPlan::Done(chat_id)) } else { Err(StartRefusal::StartChatArchived) };
        }
        // A retry of a start a change overtook, or of a finished start a
        // user change moved past, never designates.
        if state.retired_starts.contains(&chat_id) || state.superseded_starts.contains(&chat_id) {
            return Err(StartRefusal::Superseded);
        }
        if chats.iter().any(|chat| chat.id == chat_id && chat.archived) {
            return Err(StartRefusal::StartChatArchived);
        }
        if state.is_disabled() {
            return Err(StartRefusal::Disabled);
        }
        if !state.is_enabled() {
            return Err(StartRefusal::NotEnabled);
        }
        if state.current.as_ref().is_some_and(|entry| {
            entry.assistant.current(chats).is_some_and(|chat| !chat.archived)
        }) {
            return Err(StartRefusal::AlreadyDesignated);
        }
        if state.generation.is_empty() {
            state.generation = crate::new_id();
        }
        state.pending_start = Some(PendingStart {
            key: key.to_owned(),
            observed_generation: state.generation.clone(),
            chat_id: chat_id.clone(),
        });
        if let Err(error) = state.save_user() {
            state.pending_start = None;
            return Err(error.into());
        }
        Ok(StartPlan::Create(chat_id))
    }

    /// Designate the chat a start created, if the generation it observed is
    /// still current, and drop the journal either way.
    pub fn finish_start(&self, key: &str, chat: &Chat) -> Result<(), StartRefusal> {
        let mut state = lock(&self.state);
        let Some(pending) = state.pending_start.clone().filter(|p| p.key == key && p.chat_id == chat.id) else {
            return match &state.current {
                Some(entry) if entry.assistant.chat_id == chat.id => Ok(()),
                _ => Err(StartRefusal::Superseded),
            };
        };
        state.pending_start = None;
        let designated = match Self::set_if_generation_locked(&mut state, chat, &pending.observed_generation) {
            Ok(true) => {
                state.last_start = Some(chat.id.clone());
                if let Err(error) = state.save() {
                    tracing::warn!(%error, "could not record the finished Mast Manager start");
                }
                true
            }
            Ok(false) => {
                state.supersede(&pending.chat_id);
                state.save().map(|()| false)?
            }
            Err(error) => {
                state.pending_start = Some(pending);
                return Err(error.into());
            }
        };
        if designated { Ok(()) } else { Err(StartRefusal::Superseded) }
    }

    /// The journaled start, for the startup reconcile: `Some((key, chat))`
    /// when it can still designate. A journal the generation has moved past
    /// is dropped here.
    pub fn pending_start(&self) -> Option<(String, String)> {
        let mut state = lock(&self.state);
        state.drop_stale_start();
        state.pending_start.clone().map(|pending| (pending.key, pending.chat_id))
    }

    /// Chats of superseded starts still to be archived that this store
    /// does not designate.
    pub fn superseded_start_chats(&self) -> Vec<String> {
        let state = lock(&self.state);
        state.superseded_starts.iter().filter(|id| !state.designates(id)).cloned().collect()
    }

    /// Archive every chat a superseded start made and left unarchived, so
    /// no orphan Manager chat stays in the sidebar, then take it off the
    /// list: a chat the user unarchives later is never archived again. Each
    /// is checked under the lock just before it is archived, with the lock
    /// released for the archive itself; a Set that designates it meanwhile
    /// wins, and the chat is unarchived again if this pass archived it. A chat not made yet stays
    /// listed for a start still creating it, and one whose removal cannot
    /// be saved stays listed too.
    pub(crate) fn archive_superseded_starts(&self, workspace: &crate::WorkspaceHost) {
        let mut changed = false;
        let still_superseded =
            |state: &State, chat_id: &str| state.superseded_starts.iter().any(|id| id == chat_id) && !state.designates(chat_id);
        for chat_id in self.superseded_start_chats() {
            if !still_superseded(&lock(&self.state), &chat_id) {
                continue;
            }
            // `made`: this pass archived it, so only this pass may undo it.
            let (archived, made) = match workspace.chat(&chat_id) {
                Ok(Some(chat)) if chat.archived => (true, false),
                Ok(Some(_)) => match workspace.set_chat_archived(&chat_id, true) {
                    Ok(_) => {
                        changed = true;
                        (true, true)
                    }
                    Err(error) => {
                        tracing::warn!(%error, chat_id, "could not archive a superseded Mast Manager chat");
                        (false, false)
                    }
                },
                _ => (false, false),
            };
            if !archived {
                continue;
            }
            #[cfg(debug_assertions)]
            if let Some(hook) = lock(&self.test_after_archive).take() {
                hook(self);
            }
            let mut state = lock(&self.state);
            if !still_superseded(&state, &chat_id) {
                // Designated while it was being archived: the Set wins. An
                // archive someone else made (the user's) stays.
                if made && state.designates(&chat_id) {
                    drop(state);
                    if let Err(error) = workspace.set_chat_archived(&chat_id, false) {
                        tracing::warn!(%error, chat_id, "could not unarchive a newly designated Mast Manager chat");
                    }
                    changed = true;
                }
                continue;
            }
            let kept = std::mem::take(&mut state.superseded_starts);
            state.superseded_starts = kept.iter().filter(|id| **id != chat_id).cloned().collect();
            if let Err(error) = state.save() {
                tracing::warn!(%error, chat_id, "could not save the archived Mast Manager start");
                state.superseded_starts = kept;
            }
        }
        if changed && let Err(error) = workspace.persist_registry_now() {
            tracing::warn!(%error, "could not save the archived Mast Manager chats");
        }
    }

    /// Finish a start a crash interrupted: create its chat and designate it,
    /// unless a user change moved the generation since (then the journal is
    /// dropped).
    pub(crate) fn reconcile_start(&self, workspace: &crate::WorkspaceHost) {
        let pending = self.pending_start();
        self.archive_superseded_starts(workspace);
        let Some((key, chat_id)) = pending else {
            return;
        };
        if let Err(error) = self.complete_start(workspace, &key, &chat_id) {
            tracing::warn!(%error, chat_id, "could not finish the interrupted Mast Manager start");
        }
    }

    /// Create the chat [`Self::begin_start`] named and designate it. When a
    /// user change superseded the start, the chat it made is archived, so no
    /// orphan Manager chat is left in the sidebar.
    pub fn complete_start(&self, workspace: &crate::WorkspaceHost, key: &str, chat_id: &str) -> Result<(), StartRefusal> {
        let chat = create_start_chat(workspace, chat_id).map_err(|error| StartRefusal::Io(error.to_string()))?;
        let finished = self.finish_start(key, &chat);
        if finished == Err(StartRefusal::Superseded) {
            self.archive_superseded_starts(workspace);
        }
        finished
    }

    /// The live designation, or a parked one, that covers `from`.
    pub(crate) fn observe_hand_off(&self, from: &Chat, chats: &[Chat]) -> Option<StoredAssistant> {
        let state = lock(&self.state);
        [&state.current, &state.parked]
            .into_iter()
            .flatten()
            .find(|entry| entry.assistant.covers(from, chats))
            .cloned()
    }

    /// Move the designation (live or parked) that `observed` saw on `from`
    /// to `successor`, recording `from` in its chain. While the file could
    /// not be read this succeeds and moves nothing.
    pub(crate) fn transfer_for_hand_off(
        &self,
        from: &Chat,
        successor: &str,
        chats: &[Chat],
        observed: Option<&StoredAssistant>,
    ) -> io::Result<()> {
        let mut state = lock(&self.state);
        if state.store.load_failed() || state.store.contains(successor) {
            return Ok(());
        }
        let mut current = state.current.clone();
        let mut parked = state.parked.clone();
        for slot in [&mut current, &mut parked] {
            if slot.as_ref() == observed
                && let Some(entry) = slot
                && entry.assistant.covers(from, chats)
            {
                entry.assistant.push_chain(&from.id);
                entry.assistant.chat_id = successor.to_owned();
                entry.assistant.scheduled_task = None;
                entry.revision = Some(crate::new_id());
                break;
            }
        }
        let generation = if current != state.current || parked != state.parked {
            crate::new_id()
        } else {
            state.generation.clone()
        };
        let mut snapshot = state.snapshot();
        snapshot.roles = current.clone();
        snapshot.parked = parked.clone();
        snapshot.generation = Some(generation.clone());
        snapshot.completed_handoffs.insert(successor.to_owned());
        snapshot.superseded_starts.retain(|id| id != successor);
        state.store.write(&snapshot)?;
        state.store.set_completed(snapshot.completed_handoffs);
        state.current = current;
        state.parked = parked;
        state.generation = generation;
        state.superseded_starts = snapshot.superseded_starts;
        Ok(())
    }

    /// The Mast Manager's own hand-off: move the designation `observed` saw
    /// on `from` to `successor`, only if it is still that one. `Ok(false)`
    /// when a user change or another hand-off won: nothing is written, and
    /// `successor` is not recorded as completed, so a retry is refused
    /// rather than replayed.
    pub(crate) fn transfer_mast_manager(&self, from: &Chat, successor: &str, observed: &StoredAssistant) -> io::Result<bool> {
        let mut state = lock(&self.state);
        if state.store.load_failed() {
            return Ok(false);
        }
        let mut current = state.current.clone();
        let mut parked = state.parked.clone();
        let Some(entry) = [&mut current, &mut parked]
            .into_iter()
            .find(|slot| slot.as_ref() == Some(observed))
            .and_then(Option::as_mut)
            .filter(|entry| entry.assistant.chat_id == from.id)
        else {
            return Ok(false);
        };
        entry.assistant.push_chain(&from.id);
        entry.assistant.chat_id = successor.to_owned();
        entry.assistant.scheduled_task = None;
        entry.revision = Some(crate::new_id());
        let generation = crate::new_id();
        let mut snapshot = state.snapshot();
        snapshot.roles = current.clone();
        snapshot.parked = parked.clone();
        snapshot.generation = Some(generation.clone());
        snapshot.completed_handoffs.insert(successor.to_owned());
        snapshot.superseded_starts.retain(|id| id != successor);
        state.store.write(&snapshot)?;
        state.store.set_completed(snapshot.completed_handoffs);
        state.current = current;
        state.parked = parked;
        state.generation = generation;
        state.superseded_starts = snapshot.superseded_starts;
        Ok(true)
    }

    /// The designation (live or parked) names `to`, handed off from `from`:
    /// `from` is the last chat in its chain.
    pub(crate) fn designates_hand_off(&self, from: &str, to: &str) -> bool {
        let state = lock(&self.state);
        from != to
            && [&state.current, &state.parked].into_iter().flatten().any(|entry| {
                entry.assistant.chat_id == to && entry.assistant.chain.last().is_some_and(|last| last == from)
            })
    }

    /// `chat_id` is the chat of the live or the parked designation.
    pub(crate) fn designates(&self, chat_id: &str) -> bool {
        lock(&self.state).designates(chat_id)
    }

    pub fn get(&self) -> Option<MastManagerDesignation> {
        lock(&self.state)
            .current
            .as_ref()
            .map(|entry| entry.assistant.clone())
    }

    /// A cheap pre-check, under the lock with no clone: `chat_id` may be the
    /// Mast Manager only when it is the designated chat, or the designation
    /// is a scheduled task (whose runs have their own ids). `false` means it
    /// is certainly not.
    pub fn may_be_assistant(&self, chat_id: &str) -> bool {
        lock(&self.state)
            .current
            .as_ref()
            .is_some_and(|entry| entry.assistant.chat_id == chat_id || entry.assistant.scheduled_task.is_some())
    }

    /// `chat` is the Mast Manager. `chats` is read only for a scheduled run
    /// the designation does not match directly (a merged imported task).
    pub fn is_assistant(&self, chat: &Chat, chats: impl FnOnce() -> Vec<Chat>) -> bool {
        let Some(assistant) = self.get() else {
            return false;
        };
        assistant.covers(chat, &[])
            || (assistant.scheduled_task.is_some()
                && chat.scheduled_task_info.is_some()
                && assistant.covers(chat, &chats()))
    }
}

/// `superseded` with `chat_id` added once, keeping the newest
/// [`SUPERSEDED_STARTS_KEPT`].
fn with_superseded(superseded: &[String], chat_id: &str) -> Vec<String> {
    let mut superseded = superseded.to_vec();
    if !superseded.iter().any(|id| id == chat_id) {
        superseded.push(chat_id.to_owned());
        let excess = superseded.len().saturating_sub(SUPERSEDED_STARTS_KEPT);
        superseded.drain(..excess);
    }
    superseded
}

/// The chat a `StartMastManager` with `key` creates on `device_id`. The
/// namespace keeps a key that happens to name an existing chat id from
/// designating that chat.
pub fn start_chat_id(device_id: &str, key: &str) -> String {
    mast_proto::derive_id(&format!("mast-manager-start:{device_id}:{key}"), mast_proto::work_outline::roles::CHAT)
}

/// Create the chat a start named: no Space, on this device. An existing
/// chat (a retry, or the startup reconcile) is kept as it is.
pub(crate) fn create_start_chat(
    workspace: &crate::WorkspaceHost,
    chat_id: &str,
) -> Result<Chat, crate::EngineError> {
    workspace.create_chat(chat_id, None, Some(workspace.device_id()), None, None)?;
    workspace.persist_registry_now()?;
    workspace
        .chat(chat_id)?
        .ok_or_else(|| crate::EngineError::Other("the Mast Manager chat is missing".into()))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn chat(id: &str, task: Option<&str>) -> Chat {
        let mut chat = serde_json::json!({
            "id": id, "deviceId": "d1", "archived": false, "spaceId": "s1",
            "createdAt": "2026-11-01T00:00:00Z"
        });
        if let Some(task) = task {
            chat["scheduledTaskInfo"] =
                serde_json::json!({ "taskId": task, "taskName": "Briefing", "runId": id });
        }
        serde_json::from_value(chat).unwrap()
    }

    #[test]
    fn an_old_store_file_moves_to_the_new_name_once() {
        let dir = tempfile::tempdir().unwrap();
        let old = dir.path().join("personal-assistant.json");
        let store = MastManagerStore::default();
        store.set_store(dir.path().join("scratch.json"));
        store.set(&chat("assistant", None)).unwrap();
        std::fs::rename(dir.path().join("scratch.json"), &old).unwrap();
        std::fs::write(dir.path().join("personal-assistant.json.corrupt"), b"{ not json").unwrap();

        let path = store_path(dir.path());
        assert_eq!(path, dir.path().join(STORE_FILE));
        assert!(!old.exists());
        assert!(!dir.path().join("personal-assistant.json.corrupt").exists());
        assert_eq!(std::fs::read(dir.path().join("mast-manager.json.corrupt")).unwrap(), b"{ not json");
        let reopened = MastManagerStore::default();
        reopened.set_store(path);
        assert_eq!(reopened.get().map(|a| a.chat_id), Some("assistant".to_owned()));
    }

    #[test]
    fn a_new_store_file_wins_over_an_old_one() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join(STORE_FILE), b"null").unwrap();
        std::fs::write(dir.path().join("personal-assistant.json"), b"{ old }").unwrap();
        let path = store_path(dir.path());
        assert_eq!(std::fs::read(&path).unwrap(), b"null");
        assert!(!dir.path().join("personal-assistant.json").exists());
    }

    #[test]
    fn no_store_file_is_left_alone() {
        let dir = tempfile::tempdir().unwrap();
        let path = store_path(dir.path());
        assert!(!path.exists());
    }

    #[test]
    fn empty_observation_survives_restart_and_an_intervening_clear_wins() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("mast-manager.json");
        let store = MastManagerStore::default();
        store.set_store(path.clone());
        let generation = store.observe_empty_generation().unwrap().unwrap();
        drop(store);
        let reopened = MastManagerStore::default();
        reopened.set_store(path.clone());
        reopened.clear().unwrap();
        drop(reopened);
        let recovered = MastManagerStore::default();
        recovered.set_store(path);
        assert!(!recovered.set_if_empty_generation(&chat("candidate", None), &generation).unwrap());
        assert!(recovered.get().is_none());
    }

    #[test]
    fn legacy_reader_can_load_a_designation_with_generation_metadata() {
        #[derive(Deserialize)]
        #[serde(rename_all = "camelCase")]
        struct LegacySnapshot {
            roles: Option<StoredAssistant>,
            completed_handoffs: std::collections::HashSet<String>,
        }
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("mast-manager.json");
        let store = MastManagerStore::default();
        store.set_store(path.clone());
        store.set(&chat("assistant", None)).unwrap();
        let legacy: LegacySnapshot = serde_json::from_slice(&std::fs::read(path).unwrap()).unwrap();
        assert_eq!(legacy.roles.unwrap().assistant.chat_id, "assistant");
        assert!(legacy.completed_handoffs.is_empty());
    }

    #[test]
    fn legacy_writer_dropping_generation_invalidates_an_observation() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("mast-manager.json");
        let store = MastManagerStore::default();
        store.set_store(path.clone());
        let observed = store.observe_empty_generation().unwrap().unwrap();
        drop(store);
        std::fs::write(&path, br#"{"roles":null,"completedHandoffs":[]}"#).unwrap();
        let reopened = MastManagerStore::default();
        reopened.set_store(path);
        assert!(!reopened.set_if_empty_generation(&chat("candidate", None), &observed).unwrap());
    }

    #[test]
    fn set_replaces_and_survives_a_reload() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("mast-manager.json");
        let store = MastManagerStore::default();
        store.set_store(path.clone());
        store.set(&chat("a", None)).unwrap();
        store.set(&chat("b", Some("t1"))).unwrap();
        assert!(!store.is_assistant(&chat("a", None), Vec::new));
        assert!(store.is_assistant(&chat("b", Some("t1")), Vec::new));
        // A later run of the same task is the assistant too.
        assert!(store.is_assistant(&chat("c", Some("t1")), Vec::new));

        let reloaded = MastManagerStore::default();
        reloaded.set_store(path.clone());
        assert_eq!(reloaded.get().map(|a| a.chat_id), Some("b".into()));
        assert!(reloaded.is_assistant(&chat("c", Some("t1")), Vec::new));

        reloaded.clear().unwrap();
        let cleared = MastManagerStore::default();
        cleared.set_store(path);
        assert_eq!(cleared.get(), None);
    }

    #[test]
    fn a_native_run_of_a_merged_designated_task_is_the_assistant() {
        let store = MastManagerStore::default();
        store.set(&chat("imported", Some("legacy"))).unwrap();
        let mut merged = chat("imported", Some("native"));
        merged.scheduled_task_info.as_mut().unwrap().legacy_task_id = Some("legacy".into());
        let native_run = chat("native-run", Some("native"));
        let chats = vec![merged, native_run.clone()];
        assert!(store.is_assistant(&native_run, || chats.clone()));
        assert!(!store.is_assistant(&chat("other", Some("other")), || chats.clone()));
        // A direct match never reads the chat list.
        assert!(store.is_assistant(&chat("imported", None), || unreachable!()));
    }

    fn opened(path: &std::path::Path) -> MastManagerStore {
        let store = MastManagerStore::default();
        store.set_store(path.to_owned());
        store
    }

    fn file(path: &std::path::Path) -> serde_json::Value {
        serde_json::from_slice(&std::fs::read(path).unwrap()).unwrap()
    }

    fn archived(id: &str) -> Chat {
        let mut chat = chat(id, None);
        chat.archived = true;
        chat
    }

    const LEGACY_DESIGNATED: &str = r#"{"roles":{"chatId":"old","designatedAtMs":5,"revision":"r"},"completedHandoffs":[],"generation":"g"}"#;

    // F1: an old file with a designation reads as on, and is not rewritten
    // until the user changes something.
    #[test]
    fn mast_manager_migration_maps_designation_to_enabled() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("mast-manager.json");
        std::fs::write(&path, LEGACY_DESIGNATED).unwrap();
        let store = opened(&path);
        assert!(store.is_enabled());
        assert_eq!(store.get().map(|a| a.chat_id), Some("old".into()));
        assert!(store.is_assistant(&chat("old", None), Vec::new));
        assert_eq!(store.observe_empty_generation().unwrap(), None);
        assert_eq!(std::fs::read_to_string(&path).unwrap(), LEGACY_DESIGNATED, "no rewrite on load");
        store.set_enabled(true).unwrap();
        assert_eq!(file(&path)["enabled"], true);
        assert_eq!(file(&path)["roles"]["chatId"], "old");
    }

    // F4: an older Mast keeps only the legacy fields when it saves. The
    // next load migrates again: a designation reads as on, and a chat
    // parked while the Manager was off is lost (accepted).
    #[test]
    fn legacy_writer_round_trip_remigrates() {
        let legacy_write = |path: &std::path::Path| {
            let current = file(path);
            let mut roles = current["roles"].clone();
            if let Some(roles) = roles.as_object_mut() {
                roles.retain(|key, _| ["chatId", "designatedAtMs", "scheduledTask"].contains(&key.as_str()));
            }
            let legacy = serde_json::json!({
                "roles": roles,
                "completedHandoffs": current["completedHandoffs"],
                "generation": current["generation"],
            });
            std::fs::write(path, legacy.to_string()).unwrap();
        };
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("mast-manager.json");
        let store = opened(&path);
        store.set(&chat("on", None)).unwrap();
        legacy_write(&path);
        let reopened = opened(&path);
        assert!(reopened.is_enabled());
        assert_eq!(reopened.get().map(|a| a.chat_id), Some("on".into()));

        reopened.set_enabled(false).unwrap();
        assert!(file(&path)["parked"].is_object());
        legacy_write(&path);
        let reopened = opened(&path);
        assert!(!reopened.is_enabled());
        reopened.set_enabled(true).unwrap();
        assert_eq!(reopened.get(), None, "the parked chat did not survive the older write");
    }

    // F2: an old file without a designation reads as off; a standing
    // Assistant launch may still designate, which turns it on, and while
    // the user has turned it off a launch designates nothing.
    #[test]
    fn mast_manager_without_designation_is_off_until_a_launch_designates() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("mast-manager.json");
        std::fs::write(&path, r#"{"roles":null,"completedHandoffs":[]}"#).unwrap();
        let store = opened(&path);
        assert!(!store.is_enabled());
        let observed = store.observe_empty_generation().unwrap().unwrap();
        assert!(file(&path).get("enabled").is_none(), "an automatic save keeps the legacy state");
        assert!(store.set_if_empty_generation(&chat("assistant", None), &observed).unwrap());
        assert!(store.is_enabled());
        assert_eq!(file(&path)["enabled"], true);

        store.set_enabled(false).unwrap();
        assert_eq!(store.observe_empty_generation().unwrap(), None);
        assert!(!store.set_if_empty_generation(&chat("other", None), &observed).unwrap());
    }

    // F3: turned off, an older binary reads no designation.
    #[test]
    fn disabled_designation_invisible_to_legacy_reader() {
        #[derive(Deserialize)]
        #[serde(rename_all = "camelCase")]
        struct LegacySnapshot {
            roles: Option<StoredAssistant>,
            #[allow(dead_code)]
            completed_handoffs: HashSet<String>,
        }
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("mast-manager.json");
        let store = opened(&path);
        store.set(&chat("assistant", None)).unwrap();
        store.set_enabled(false).unwrap();
        let legacy: LegacySnapshot = serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
        assert!(legacy.roles.is_none());
        assert_eq!(file(&path)["parked"]["chatId"], "assistant");
    }

    // F5: an unparsable file is kept: the store is off in memory and
    // automatic saves do nothing.
    #[test]
    fn corrupt_store_is_not_overwritten_on_load() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("mast-manager.json");
        std::fs::write(&path, b"{ not json").unwrap();
        let store = opened(&path);
        assert!(!store.is_enabled());
        assert_eq!(store.get(), None);
        assert_eq!(store.observe_empty_generation().unwrap(), None);
        assert_eq!(store.begin_start("k", "dev", &[]), Err(StartRefusal::Disabled));
        assert_eq!(std::fs::read(&path).unwrap(), b"{ not json");
        assert!(!dir.path().join("mast-manager.json.corrupt").exists());
    }

    #[test]
    fn unreadable_store_is_off_and_not_written() {
        let dir = tempfile::tempdir().unwrap();
        // A directory in the file's place: a read error other than NotFound.
        let path = dir.path().join("mast-manager.json");
        std::fs::create_dir(&path).unwrap();
        let store = opened(&path);
        assert!(!store.is_enabled());
        assert_eq!(store.observe_empty_generation().unwrap(), None);
        assert!(path.is_dir());
    }

    #[test]
    fn corrupt_store_backed_up_before_user_write() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("mast-manager.json");
        std::fs::write(&path, b"{ not json").unwrap();
        let store = opened(&path);
        store.set(&chat("assistant", None)).unwrap();
        assert_eq!(std::fs::read(dir.path().join("mast-manager.json.corrupt")).unwrap(), b"{ not json");
        assert_eq!(file(&path)["roles"]["chatId"], "assistant");
        assert!(opened(&path).is_assistant(&chat("assistant", None), Vec::new));
    }

    #[test]
    fn handoff_completes_while_store_load_failed() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("mast-manager.json");
        std::fs::write(&path, b"{ not json").unwrap();
        let store = opened(&path);
        let from = chat("from", None);
        let observed = store.observe_hand_off(&from, &[]);
        assert!(observed.is_none());
        store.transfer_for_hand_off(&from, "successor", &[], observed.as_ref()).unwrap();
        assert_eq!(std::fs::read(&path).unwrap(), b"{ not json");
    }

    // F7: turning it back on restores the parked designation with its chain.
    #[test]
    fn reenable_restores_parked_designation() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("mast-manager.json");
        let store = opened(&path);
        let first = chat("first", None);
        store.set(&first).unwrap();
        let observed = store.observe_hand_off(&first, &[]);
        store.transfer_for_hand_off(&first, "second", &[], observed.as_ref()).unwrap();
        store.set_enabled(false).unwrap();
        assert!(!store.is_assistant(&chat("second", None), Vec::new));
        let store = opened(&path);
        assert!(!store.is_enabled());
        store.set_enabled(true).unwrap();
        let restored = store.get().unwrap();
        assert_eq!(restored.chat_id, "second");
        assert_eq!(restored.chain, vec!["first".to_owned()]);
        assert!(file(&path).get("parked").is_none());
    }

    // F11: a hand-off moves the live or the parked designation, appends the
    // source to the chain once, and a repeated completion moves nothing.
    #[test]
    fn handoff_keeps_mast_manager_designation() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("mast-manager.json");
        let store = opened(&path);
        let a = chat("a", None);
        store.set(&a).unwrap();
        let observed = store.observe_hand_off(&a, &[]);
        store.transfer_for_hand_off(&a, "b", &[], observed.as_ref()).unwrap();
        store.transfer_for_hand_off(&a, "b", &[], observed.as_ref()).unwrap();
        assert_eq!(store.get().unwrap().chain, vec!["a".to_owned()]);

        // Parked: the hand-off moves it while off, and it comes back moved.
        store.set_enabled(false).unwrap();
        let b = chat("b", None);
        let observed = store.observe_hand_off(&b, &[]);
        assert!(observed.is_some(), "the parked designation is observed");
        store.transfer_for_hand_off(&b, "c", &[], observed.as_ref()).unwrap();
        assert_eq!(store.get(), None);
        assert_eq!(file(&path)["parked"]["chatId"], "c");
        store.set_enabled(true).unwrap();
        let moved = store.get().unwrap();
        assert_eq!(moved.chat_id, "c");
        assert_eq!(moved.chain, vec!["a".to_owned(), "b".to_owned()]);

        // An observation another change replaced moves nothing.
        let c = chat("c", None);
        let stale = store.observe_hand_off(&c, &[]);
        store.set(&c).unwrap();
        store.transfer_for_hand_off(&c, "d", &[], stale.as_ref()).unwrap();
        assert_eq!(store.get().unwrap().chat_id, "c");
    }

    // F': the Mast Manager's own hand-off moves the designation only if it
    // is still the one observed. A user Clear or Set in between wins, writes
    // nothing and records no completed hand-off.
    #[test]
    fn mast_manager_transfer_loses_to_user_change() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("mast-manager.json");
        let store = opened(&path);
        let a = chat("a", None);
        store.set(&a).unwrap();
        let observed = store.observe_hand_off(&a, &[]).unwrap();
        store.clear().unwrap();
        let before = std::fs::read(&path).unwrap();
        assert!(!store.transfer_mast_manager(&a, "b", &observed).unwrap());
        assert_eq!(std::fs::read(&path).unwrap(), before);
        assert!(file(&path)["completedHandoffs"].as_array().unwrap().is_empty());

        store.set(&a).unwrap();
        let observed = store.observe_hand_off(&a, &[]).unwrap();
        store.set(&chat("picked", None)).unwrap();
        assert!(!store.transfer_mast_manager(&a, "b", &observed).unwrap());
        assert_eq!(store.get().map(|m| m.chat_id), Some("picked".into()));

        store.set(&a).unwrap();
        let observed = store.observe_hand_off(&a, &[]).unwrap();
        assert!(store.transfer_mast_manager(&a, "b", &observed).unwrap());
        assert!(store.designates_hand_off("a", "b"));
        assert!(!store.designates_hand_off("other", "b"));
        assert!(!store.designates_hand_off("b", "b"));
    }

    // F8/F10: the journal survives a crash, and a user change in between wins.
    #[test]
    fn start_recovery_respects_intervening_clear() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("mast-manager.json");
        let store = opened(&path);
        store.set_enabled(true).unwrap();
        let StartPlan::Create(chat_id) = store.begin_start("key", "dev", &[]).unwrap() else { panic!() };
        store.clear().unwrap();
        assert_eq!(store.finish_start("key", &chat(&chat_id, None)), Err(StartRefusal::Superseded));
        assert_eq!(store.get(), None);
        assert!(file(&path).get("pendingStart").is_none());

        // The same after a restart: the stale journal is dropped.
        store.begin_start("key-2", "dev", &[]).unwrap();
        store.set_enabled(false).unwrap();
        let reopened = opened(&path);
        assert_eq!(reopened.pending_start(), None);
        assert!(file(&path).get("pendingStart").is_none());
    }

    #[test]
    fn start_journal_reconciled_at_startup() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("mast-manager.json");
        let store = opened(&path);
        store.set_enabled(true).unwrap();
        let StartPlan::Create(chat_id) = store.begin_start("key", "dev", &[]).unwrap() else { panic!() };
        assert_eq!(chat_id, start_chat_id("dev", "key"));
        drop(store);
        let reopened = opened(&path);
        assert_eq!(reopened.pending_start(), Some(("key".into(), chat_id.clone())));
        // Another key waits; the same key resumes the same chat.
        assert_eq!(reopened.begin_start("other", "dev", &[]), Err(StartRefusal::InProgress));
        assert_eq!(reopened.begin_start("key", "dev", &[]), Ok(StartPlan::Create(chat_id.clone())));
        reopened.finish_start("key", &chat(&chat_id, None)).unwrap();
        assert_eq!(reopened.get().map(|a| a.chat_id), Some(chat_id.clone()));
        assert_eq!(reopened.pending_start(), None);
        // A retry after it finished returns the same chat.
        assert_eq!(reopened.begin_start("key", "dev", &[chat(&chat_id, None)]), Ok(StartPlan::Done(chat_id)));
    }

    // F9.
    #[test]
    fn start_refused_when_designated_or_disabled() {
        let dir = tempfile::tempdir().unwrap();
        let store = opened(&dir.path().join("mast-manager.json"));
        let live = chat("live", None);
        store.set(&live).unwrap();
        assert_eq!(store.begin_start("k", "dev", std::slice::from_ref(&live)), Err(StartRefusal::AlreadyDesignated));
        store.set_enabled(false).unwrap();
        assert_eq!(store.begin_start("k", "dev", std::slice::from_ref(&live)), Err(StartRefusal::Disabled));
    }

    #[test]
    fn start_refused_until_enabled() {
        let dir = tempfile::tempdir().unwrap();
        let store = opened(&dir.path().join("mast-manager.json"));
        assert_eq!(store.begin_start("k", "dev", &[]), Err(StartRefusal::NotEnabled));
        store.set_enabled(true).unwrap();
        assert!(matches!(store.begin_start("k", "dev", &[]), Ok(StartPlan::Create(_))));
    }

    // A Start whose chat was never created no longer blocks a new key once
    // a user change or the switch has moved past it.
    #[test]
    fn new_key_start_after_failed_create_not_blocked() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("mast-manager.json");
        let store = opened(&path);
        store.set_enabled(true).unwrap();
        // The create fails: no finish_start.
        assert!(matches!(store.begin_start("k1", "dev", &[]), Ok(StartPlan::Create(_))));
        assert_eq!(store.begin_start("k2", "dev", &[]), Err(StartRefusal::InProgress));
        store.clear().unwrap();
        assert!(matches!(store.begin_start("k2", "dev", &[]), Ok(StartPlan::Create(_))));

        // While off, the journal is dropped; on again, a new key starts.
        store.set_enabled(false).unwrap();
        assert_eq!(store.begin_start("k3", "dev", &[]), Err(StartRefusal::Disabled));
        assert!(file(&path).get("pendingStart").is_none());
        store.set_enabled(true).unwrap();
        assert!(matches!(store.begin_start("k3", "dev", &[]), Ok(StartPlan::Create(_))));
    }

    // A same-key retry after a user change never designates: the start is
    // Superseded, at once and on every later retry, and its chat is listed
    // for archiving. A journal the generation moved past without a user
    // change (dropped by Start or the reconcile) is treated the same way.
    #[test]
    fn same_key_retry_after_user_change_is_superseded() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("mast-manager.json");
        let store = opened(&path);
        store.set_enabled(true).unwrap();
        let StartPlan::Create(chat_id) = store.begin_start("k", "dev", &[]).unwrap() else { panic!() };
        store.clear().unwrap();
        assert!(file(&path).get("pendingStart").is_none(), "Clear drops the journal");
        assert_eq!(store.begin_start("k", "dev", &[]), Err(StartRefusal::Superseded));
        assert_eq!(store.finish_start("k", &chat(&chat_id, None)), Err(StartRefusal::Superseded));
        assert_eq!(store.get(), None);
        assert_eq!(store.superseded_start_chats(), vec![chat_id.clone()]);
        // It survives a restart.
        let reopened = opened(&path);
        assert_eq!(reopened.begin_start("k", "dev", &[]), Err(StartRefusal::Superseded));

        // A journal made stale by a launch's designation, not a user change.
        let StartPlan::Create(other) = reopened.begin_start("k2", "dev", &[]).unwrap() else { panic!() };
        {
            let mut state = lock(&reopened.state);
            state.generation = "moved".into();
        }
        assert_eq!(reopened.begin_start("k2", "dev", &[]), Err(StartRefusal::Superseded));
        assert!(reopened.superseded_start_chats().contains(&other));
        assert!(file(&path).get("pendingStart").is_none());
    }

    // (C) A same-key retry whose designated chat is archived or gone is an
    // error, not Done: its id cannot be made again.
    #[test]
    fn same_key_start_after_archive_reports_error() {
        let dir = tempfile::tempdir().unwrap();
        let store = opened(&dir.path().join("mast-manager.json"));
        store.set_enabled(true).unwrap();
        let StartPlan::Create(chat_id) = store.begin_start("k", "dev", &[]).unwrap() else { panic!() };
        store.finish_start("k", &chat(&chat_id, None)).unwrap();
        let live = [chat(&chat_id, None)];
        assert_eq!(store.begin_start("k", "dev", &live), Ok(StartPlan::Done(chat_id.clone())));
        assert_eq!(store.begin_start("k", "dev", &[archived(&chat_id)]), Err(StartRefusal::StartChatArchived));
        assert_eq!(store.begin_start("k", "dev", &[]), Err(StartRefusal::StartChatArchived));
        // Its archived chat cannot be designated by a retry after a Clear.
        store.clear().unwrap();
        assert_eq!(store.begin_start("k", "dev", &[archived(&chat_id)]), Err(StartRefusal::Superseded));
        assert!(matches!(store.begin_start("k-new", "dev", &[archived(&chat_id)]), Ok(StartPlan::Create(_))));
    }

    // The nit: a user write that fails after the backup lifted the guard
    // puts the guard back, so an automatic save cannot replace the file.
    #[cfg(unix)]
    #[test]
    fn failed_write_after_backup_keeps_load_failed() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("mast-manager.json");
        std::fs::write(&path, b"{ not json").unwrap();
        // The backup overwrites an existing file; the write needs a new
        // file in the directory, which a read-only directory refuses.
        std::fs::write(dir.path().join("mast-manager.json.corrupt"), b"").unwrap();
        let store = opened(&path);
        std::fs::set_permissions(dir.path(), std::fs::Permissions::from_mode(0o555)).unwrap();
        let set = store.set(&chat("c", None));
        std::fs::set_permissions(dir.path(), std::fs::Permissions::from_mode(0o755)).unwrap();
        if set.is_ok() {
            // Running as root: permissions do not apply.
            return;
        }
        assert_eq!(std::fs::read(dir.path().join("mast-manager.json.corrupt")).unwrap(), b"{ not json");
        assert!(lock(&store.state).store.load_failed(), "the guard is back");
        assert!(!store.is_enabled());
        store.transfer_for_hand_off(&chat("a", None), "b", &[], None).unwrap();
        lock(&store.state).save().unwrap();
        assert_eq!(std::fs::read(&path).unwrap(), b"{ not json", "no automatic save replaced the file");
    }

    // Set, Clear and the switch each drop a pending start.
    #[test]
    fn user_changes_drop_pending_start() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("mast-manager.json");
        let store = opened(&path);
        store.set_enabled(true).unwrap();
        store.begin_start("k1", "dev", &[]).unwrap();
        store.set(&chat("picked", None)).unwrap();
        assert!(file(&path).get("pendingStart").is_none());
        store.clear().unwrap();
        store.begin_start("k2", "dev", &[]).unwrap();
        store.set_enabled(true).unwrap();
        assert!(file(&path).get("pendingStart").is_none());
        assert_eq!(store.pending_start(), None);
    }

    // A user change whose save fails leaves memory as it was: no authority
    // is granted that the file does not hold.
    #[test]
    fn failed_user_save_grants_no_authority() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("mast-manager.json");
        let store = opened(&path);
        // A directory where the file goes: every save fails.
        std::fs::create_dir(&path).unwrap();
        assert!(store.set(&chat("c", None)).is_err());
        assert_eq!(store.get(), None);
        assert!(!store.is_enabled());
        assert!(store.set_enabled(true).is_err());
        assert!(!store.is_enabled());

        // With a parked designation, a failed enable keeps it parked.
        std::fs::remove_dir(&path).unwrap();
        store.set(&chat("c", None)).unwrap();
        store.set_enabled(false).unwrap();
        std::fs::remove_file(&path).unwrap();
        std::fs::create_dir(&path).unwrap();
        assert!(store.set_enabled(true).is_err());
        assert_eq!(store.get(), None);
        assert!(!store.is_enabled());
        assert!(store.clear().is_err());
        std::fs::remove_dir(&path).unwrap();
        store.set_enabled(true).unwrap();
        assert_eq!(store.get().map(|a| a.chat_id), Some("c".into()), "the failed Clear kept the parked chat");
    }

    // The start chat id is namespaced by device, so a key that is some
    // chat's id never designates that chat.
    #[test]
    fn start_chat_id_is_namespaced() {
        let id = start_chat_id("dev", "key");
        assert_ne!(id, mast_proto::derive_id("key", mast_proto::work_outline::roles::CHAT));
        assert_ne!(id, start_chat_id("other-dev", "key"));
        assert_eq!(id, start_chat_id("dev", "key"));
    }

    // F15: an archived or missing designated chat is replaced, by a
    // compare-and-set on the generation the start observed.
    #[test]
    fn start_replaces_archived_designation_by_generation_cas() {
        let dir = tempfile::tempdir().unwrap();
        let store = opened(&dir.path().join("mast-manager.json"));
        store.set(&chat("gone", None)).unwrap();
        let chats = [archived("gone")];
        let StartPlan::Create(chat_id) = store.begin_start("k", "dev", &chats).unwrap() else { panic!() };
        store.finish_start("k", &chat(&chat_id, None)).unwrap();
        assert_eq!(store.get().map(|a| a.chat_id), Some(chat_id));

        // A missing chat too, but a user Set in between wins.
        store.set(&chat("missing", None)).unwrap();
        let StartPlan::Create(chat_id) = store.begin_start("k2", "dev", &[]).unwrap() else { panic!() };
        store.set(&chat("picked", None)).unwrap();
        assert_eq!(store.finish_start("k2", &chat(&chat_id, None)), Err(StartRefusal::Superseded));
        assert_eq!(store.get().map(|a| a.chat_id), Some("picked".into()));
    }

    // F13: Set discards a parked designation and turns it on; Clear while
    // off clears the parked one and stays off; Clear while on stays on.
    #[test]
    fn set_and_clear_follow_the_switch() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("mast-manager.json");
        let store = opened(&path);
        store.set(&chat("a", None)).unwrap();
        store.set_enabled(false).unwrap();
        store.set(&chat("b", None)).unwrap();
        assert!(store.is_enabled());
        assert!(file(&path).get("parked").is_none());

        store.set_enabled(false).unwrap();
        store.clear().unwrap();
        assert!(!store.is_enabled());
        store.set_enabled(true).unwrap();
        assert_eq!(store.get(), None, "the parked designation was cleared");

        store.set(&chat("c", None)).unwrap();
        store.clear().unwrap();
        assert!(store.is_enabled());
        assert_eq!(file(&path)["enabled"], true);
    }
}
