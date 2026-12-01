//! The peer side of the keyed-call fence (see `docs/internal/peer-link.md`).
//!
//! A paired engine sends every agent write as `PeerKeyedCall { key, .. }`. This
//! ledger records each key durably, scoped by the calling pairing, so the caller
//! can later ask what became of a call it lost the reply to. Everything here
//! happens under one lock with check-and-mark per key, so a call and an outcome
//! query for the same key are linearized: the call writes `running` before it
//! executes, and a query for a key never seen writes the tombstone that refuses a
//! late arrival.
//!
//! A pairing is `active`, `revoking` (refuses every call while its running keys
//! drain) or `revoked`, which is permanent: it is never pruned, and re-pairing
//! creates a new pairing id with fresh keys.

use std::collections::BTreeMap;
use std::fs::File;
use std::future::Future;
use std::path::{Path, PathBuf};
use std::pin::Pin;
use std::sync::{Arc, Mutex};

use mast_proto::peer_link::{PeerCallOutcomeReply, PeerCallState};
use serde::{Deserialize, Serialize};

const LEDGER_FILE: &str = "peer-ledger.json";
const LOCK_FILE: &str = "peer-ledger.lock";
/// How long any key, tombstones included, is kept.
pub const RETENTION_MS: i64 = 7 * 24 * 60 * 60 * 1000;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum PairingState {
    Active,
    Revoking,
    Revoked,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum KeyState {
    Running,
    Applied,
    Tombstoned,
    Settled,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
struct KeyRecord {
    state: KeyState,
    at_ms: i64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    reply: Option<serde_json::Value>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    error: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
struct PairingRecord {
    state: PairingState,
    /// Kept so a revoked pairing can still ask what became of its keys.
    token_hash: String,
    #[serde(default)]
    keys: BTreeMap<String, KeyRecord>,
}

impl PairingRecord {
    fn running(&self) -> usize {
        self.keys.values().filter(|key| key.state == KeyState::Running).count()
    }

    /// A revoking pairing with nothing left running becomes `revoked`.
    fn finish_drain(&mut self) -> bool {
        if self.state == PairingState::Revoking && self.running() == 0 {
            self.state = PairingState::Revoked;
            return true;
        }
        false
    }
}

#[derive(Debug, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
struct LedgerFile {
    #[serde(default)]
    pairings: BTreeMap<String, PairingRecord>,
}

/// What the ledger decided about an arriving keyed call.
#[derive(Debug)]
pub enum Admit {
    /// Written `running`: execute the call, then [`PeerLedger::complete`] it.
    Run,
    /// A call this key already finished: answer with what it answered.
    Replay(Result<serde_json::Value, String>),
    Refused(String),
}

/// Test hook run after a key is written `running` and before its call executes.
#[doc(hidden)]
pub type KeyedCallHook = Arc<dyn Fn(String, String) -> Pin<Box<dyn Future<Output = ()> + Send>> + Send + Sync>;

pub struct PeerLedger {
    path: PathBuf,
    /// Held for the life of the ledger: one engine per data folder.
    _lock: File,
    inner: Mutex<LedgerFile>,
    hook: Mutex<Option<KeyedCallHook>>,
}

fn now_ms() -> i64 {
    crate::peer_link::now_ms()
}

impl PeerLedger {
    /// Take the exclusive lock on `data_dir`'s ledger, load it and settle: every
    /// key still `running` can no longer land, because nothing in this process
    /// executes it, so it becomes `settled`; a pairing left `revoking` has
    /// nothing draining it and becomes `revoked`. Callers bind their listener
    /// only after this returns.
    pub fn open(data_dir: &Path) -> std::io::Result<Arc<Self>> {
        let lock = std::fs::OpenOptions::new().create(true).truncate(false).write(true).open(data_dir.join(LOCK_FILE))?;
        match lock.try_lock() {
            Ok(()) => {}
            Err(std::fs::TryLockError::WouldBlock) => {
                return Err(std::io::Error::new(
                    std::io::ErrorKind::WouldBlock,
                    format!("another peer engine already holds {}; stop it or use a different data dir", data_dir.display()),
                ));
            }
            Err(std::fs::TryLockError::Error(err)) => return Err(err),
        }
        let path = data_dir.join(LEDGER_FILE);
        let mut file: LedgerFile = match std::fs::read(&path) {
            Ok(bytes) => serde_json::from_slice(&bytes).map_err(|e| std::io::Error::new(std::io::ErrorKind::InvalidData, e))?,
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => LedgerFile::default(),
            Err(err) => return Err(err),
        };
        let now = now_ms();
        let mut changed = false;
        for pairing in file.pairings.values_mut() {
            for key in pairing.keys.values_mut().filter(|key| key.state == KeyState::Running) {
                key.state = KeyState::Settled;
                key.at_ms = now;
                changed = true;
            }
            changed |= pairing.finish_drain();
        }
        let ledger = Arc::new(Self { path, _lock: lock, inner: Mutex::new(file), hook: Mutex::new(None) });
        if changed {
            ledger.persist(&ledger.inner.lock().unwrap())?;
        }
        Ok(ledger)
    }

    fn persist(&self, file: &LedgerFile) -> std::io::Result<()> {
        let bytes = serde_json::to_vec_pretty(file).map_err(std::io::Error::other)?;
        let temp = self.path.with_extension(format!("json.tmp-{}-{}", std::process::id(), uuid::Uuid::new_v4().simple()));
        crate::peer_link::write_private(&temp, &bytes)?;
        std::fs::rename(&temp, &self.path)?;
        #[cfg(unix)]
        if let Some(dir) = self.path.parent().and_then(|d| File::open(d).ok()) {
            let _ = dir.sync_all();
        }
        Ok(())
    }

    #[doc(hidden)]
    pub fn set_hook(&self, hook: Option<KeyedCallHook>) {
        *self.hook.lock().unwrap() = hook;
    }

    pub(crate) fn hook(&self) -> Option<KeyedCallHook> {
        self.hook.lock().unwrap().clone()
    }

    /// The pairing's record, created from what the registry knows about it.
    fn pairing_mut<'a>(file: &'a mut LedgerFile, peer_id: &str, token_hash: &str, paired_now: bool) -> &'a mut PairingRecord {
        let record = file.pairings.entry(peer_id.to_string()).or_insert_with(|| PairingRecord {
            // A pairing the registry no longer holds, seen for the first time, never admitted anything.
            state: if paired_now { PairingState::Active } else { PairingState::Revoked },
            token_hash: token_hash.to_string(),
            keys: BTreeMap::new(),
        });
        if record.token_hash.is_empty() {
            record.token_hash = token_hash.to_string();
        }
        if record.state == PairingState::Active && !paired_now {
            record.state = PairingState::Revoking;
        }
        record.finish_drain();
        record
    }

    /// Check and mark one arriving keyed call, atomically with the pairing's state.
    pub fn admit(&self, peer_id: &str, token_hash: &str, paired_now: bool, key: &str) -> Admit {
        let mut file = self.inner.lock().unwrap();
        let record = Self::pairing_mut(&mut file, peer_id, token_hash, paired_now);
        let refusal = match record.state {
            PairingState::Active => None,
            PairingState::Revoking => Some("pairing-revoking: this pairing is being revoked and refuses new calls".to_string()),
            PairingState::Revoked => Some("pairing-revoked: this pairing is revoked".to_string()),
        };
        if let Some(refusal) = refusal {
            let _ = self.persist(&file);
            return Admit::Refused(refusal);
        }
        match record.keys.get(key) {
            Some(existing) => match existing.state {
                KeyState::Tombstoned => Admit::Refused("this call key was fenced; the call was refused".into()),
                KeyState::Settled => Admit::Refused("this call key was settled by a restart; the call is refused".into()),
                KeyState::Running => Admit::Refused("this call key is already running".into()),
                KeyState::Applied => Admit::Replay(match (&existing.reply, &existing.error) {
                    (_, Some(error)) => Err(error.clone()),
                    (Some(reply), None) => Ok(reply.clone()),
                    (None, None) => Ok(serde_json::Value::Null),
                }),
            },
            None => {
                record.keys.insert(key.to_string(), KeyRecord { state: KeyState::Running, at_ms: now_ms(), reply: None, error: None });
                if let Err(err) = self.persist(&file) {
                    if let Some(record) = file.pairings.get_mut(peer_id) {
                        record.keys.remove(key);
                    }
                    return Admit::Refused(format!("the peer ledger could not be written: {err}"));
                }
                Admit::Run
            }
        }
    }

    /// Mark a call that ran as `applied` with its reply, and finish a drain it was holding up.
    pub fn complete(&self, peer_id: &str, key: &str, result: Result<serde_json::Value, String>) {
        let mut file = self.inner.lock().unwrap();
        let Some(record) = file.pairings.get_mut(peer_id) else { return };
        if let Some(entry) = record.keys.get_mut(key).filter(|entry| entry.state == KeyState::Running) {
            entry.state = KeyState::Applied;
            entry.at_ms = now_ms();
            match result {
                Ok(value) => entry.reply = Some(value),
                Err(error) => entry.error = Some(error),
            }
        }
        record.finish_drain();
        if let Err(err) = self.persist(&file) {
            tracing::error!(error = %err, "the peer ledger could not record an applied call");
        }
    }

    /// What became of `key`. An unseen key is written `tombstoned` and answered
    /// `refused`: the tombstone refuses any late arrival of that call.
    pub fn outcome(&self, peer_id: &str, token_hash: &str, paired_now: bool, key: &str) -> Result<PeerCallOutcomeReply, String> {
        let mut file = self.inner.lock().unwrap();
        let record = Self::pairing_mut(&mut file, peer_id, token_hash, paired_now);
        let state = record.state;
        let answer = |state| PeerCallOutcomeReply { state, reply: None, error: None };
        match state {
            PairingState::Revoking => {
                let _ = self.persist(&file);
                return Ok(answer(PeerCallState::PairingRevoking));
            }
            PairingState::Revoked => {
                let _ = self.persist(&file);
                return Ok(answer(PeerCallState::PairingRevoked));
            }
            PairingState::Active => {}
        }
        let reply = match record.keys.get(key) {
            Some(existing) => match existing.state {
                KeyState::Applied => {
                    PeerCallOutcomeReply { state: PeerCallState::Applied, reply: existing.reply.clone(), error: existing.error.clone() }
                }
                KeyState::Running => answer(PeerCallState::Pending),
                KeyState::Tombstoned => answer(PeerCallState::Refused),
                KeyState::Settled => answer(PeerCallState::Settled),
            },
            None => {
                record.keys.insert(key.to_string(), KeyRecord { state: KeyState::Tombstoned, at_ms: now_ms(), reply: None, error: None });
                if let Err(err) = self.persist(&file) {
                    if let Some(record) = file.pairings.get_mut(peer_id) {
                        record.keys.remove(key);
                    }
                    return Err(format!("the peer ledger could not be written: {err}"));
                }
                answer(PeerCallState::Refused)
            }
        };
        Ok(reply)
    }

    /// Forget a key the caller has read the answer of. Only an `applied` or
    /// `settled` key is deleted; a tombstone stays for the retention window.
    pub fn ack(&self, peer_id: &str, key: &str) -> bool {
        let mut file = self.inner.lock().unwrap();
        let Some(record) = file.pairings.get_mut(peer_id) else { return false };
        if !record.keys.get(key).is_some_and(|entry| matches!(entry.state, KeyState::Applied | KeyState::Settled)) {
            return false;
        }
        record.keys.remove(key);
        let _ = self.persist(&file);
        true
    }

    /// Bring the ledger's pairings in line with the registry's. A pairing the
    /// registry no longer holds starts to revoke; a revoking pairing with nothing
    /// running becomes revoked.
    pub fn reconcile(&self, current: &[(String, String)]) {
        let mut file = self.inner.lock().unwrap();
        let mut changed = false;
        for (id, hash) in current {
            if !file.pairings.contains_key(id) {
                Self::pairing_mut(&mut file, id, hash, true);
                changed = true;
            }
        }
        for (id, record) in file.pairings.iter_mut() {
            if record.state == PairingState::Active && !current.iter().any(|(current_id, _)| current_id == id) {
                record.state = PairingState::Revoking;
                changed = true;
            }
            changed |= record.finish_drain();
        }
        if changed {
            let _ = self.persist(&file);
        }
    }

    /// Drop keys older than the retention window. `revoked` pairings stay forever.
    pub fn prune(&self, now: i64) {
        let mut file = self.inner.lock().unwrap();
        let mut changed = false;
        for record in file.pairings.values_mut() {
            let before = record.keys.len();
            record.keys.retain(|_, key| key.state == KeyState::Running || now - key.at_ms < RETENTION_MS);
            changed |= record.keys.len() != before;
        }
        if changed {
            let _ = self.persist(&file);
        }
    }

    /// The pairing a token hash belonged to, when that pairing is revoking or revoked.
    pub fn find_ended(&self, token_hash: &str) -> Option<(String, PairingState)> {
        let file = self.inner.lock().unwrap();
        file.pairings
            .iter()
            .find(|(_, record)| record.token_hash == token_hash && record.state != PairingState::Active)
            .map(|(id, record)| (id.clone(), record.state))
    }

    /// The pairing's state, for tests and diagnostics.
    pub fn pairing_state(&self, peer_id: &str) -> Option<PairingState> {
        self.inner.lock().unwrap().pairings.get(peer_id).map(|record| record.state)
    }

    /// One key's state, for tests and diagnostics.
    pub fn key_state(&self, peer_id: &str, key: &str) -> Option<KeyState> {
        self.inner.lock().unwrap().pairings.get(peer_id)?.keys.get(key).map(|entry| entry.state)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn open() -> (tempfile::TempDir, Arc<PeerLedger>) {
        let dir = tempfile::tempdir().unwrap();
        let ledger = PeerLedger::open(dir.path()).unwrap();
        (dir, ledger)
    }

    #[test]
    fn a_key_runs_once_and_a_retry_gets_the_stored_reply() {
        let (_dir, ledger) = open();
        assert!(matches!(ledger.admit("p", "h", true, "k"), Admit::Run));
        assert!(matches!(ledger.admit("p", "h", true, "k"), Admit::Refused(_)), "a second copy while running is refused");
        ledger.complete("p", "k", Ok(serde_json::json!({"ok": 1})));
        assert!(matches!(ledger.admit("p", "h", true, "k"), Admit::Replay(Ok(v)) if v["ok"] == 1));
    }

    #[test]
    fn an_unseen_key_is_tombstoned_by_its_outcome_query_and_a_late_call_is_refused() {
        let (_dir, ledger) = open();
        assert_eq!(ledger.outcome("p", "h", true, "k").unwrap().state, PeerCallState::Refused);
        assert!(matches!(ledger.admit("p", "h", true, "k"), Admit::Refused(_)));
        assert!(!ledger.ack("p", "k"), "an ack never deletes a tombstone");
        assert_eq!(ledger.key_state("p", "k"), Some(KeyState::Tombstoned));
    }

    #[test]
    fn a_running_key_answers_pending_and_keys_are_scoped_by_pairing() {
        let (_dir, ledger) = open();
        assert!(matches!(ledger.admit("p", "h", true, "k"), Admit::Run));
        assert_eq!(ledger.outcome("p", "h", true, "k").unwrap().state, PeerCallState::Pending);
        assert_eq!(ledger.outcome("other", "h2", true, "k").unwrap().state, PeerCallState::Refused, "another pairing's key is unseen");
        assert_eq!(ledger.key_state("p", "k"), Some(KeyState::Running));
    }

    #[test]
    fn reopening_settles_running_keys_and_finishes_a_revoking_pairing() {
        let dir = tempfile::tempdir().unwrap();
        {
            let ledger = PeerLedger::open(dir.path()).unwrap();
            assert!(matches!(ledger.admit("p", "h", true, "k"), Admit::Run));
            ledger.reconcile(&[]);
            assert_eq!(ledger.pairing_state("p"), Some(PairingState::Revoking), "a running key holds the drain");
        }
        let ledger = PeerLedger::open(dir.path()).unwrap();
        assert_eq!(ledger.key_state("p", "k"), Some(KeyState::Settled));
        assert_eq!(ledger.pairing_state("p"), Some(PairingState::Revoked));
    }

    #[test]
    fn a_second_ledger_on_the_same_folder_is_refused_until_the_first_drops() {
        let dir = tempfile::tempdir().unwrap();
        let first = PeerLedger::open(dir.path()).unwrap();
        assert!(PeerLedger::open(dir.path()).is_err());
        drop(first);
        assert!(PeerLedger::open(dir.path()).is_ok());
    }

    #[test]
    fn revocation_refuses_new_calls_at_once_and_revokes_only_after_the_drain() {
        let (_dir, ledger) = open();
        assert!(matches!(ledger.admit("p", "h", true, "running"), Admit::Run));
        ledger.reconcile(&[]);
        assert!(matches!(ledger.admit("p", "h", true, "late"), Admit::Refused(m) if m.starts_with("pairing-revoking")));
        assert_eq!(ledger.outcome("p", "h", false, "running").unwrap().state, PeerCallState::PairingRevoking);
        ledger.complete("p", "running", Ok(serde_json::Value::Null));
        assert_eq!(ledger.pairing_state("p"), Some(PairingState::Revoked));
        assert_eq!(ledger.outcome("p", "h", false, "running").unwrap().state, PeerCallState::PairingRevoked);
        assert_eq!(ledger.find_ended("h").map(|(id, _)| id).as_deref(), Some("p"));
    }

    #[test]
    fn a_pairing_gone_from_the_registry_is_revoking_even_for_a_call_that_arrives_first() {
        let (_dir, ledger) = open();
        assert!(matches!(ledger.admit("p", "h", true, "a"), Admit::Run));
        assert!(matches!(ledger.admit("p", "h", false, "b"), Admit::Refused(_)), "the registry no longer lists it");
        assert_eq!(ledger.pairing_state("p"), Some(PairingState::Revoking));
        assert_eq!(ledger.key_state("p", "b"), None);
    }

    #[test]
    fn prune_drops_old_keys_but_never_a_revoked_pairing_or_a_running_key() {
        let (_dir, ledger) = open();
        assert!(matches!(ledger.admit("p", "h", true, "run"), Admit::Run));
        assert_eq!(ledger.outcome("p", "h", true, "tomb").unwrap().state, PeerCallState::Refused);
        assert!(matches!(ledger.admit("q", "hq", true, "x"), Admit::Run));
        ledger.complete("q", "x", Ok(serde_json::Value::Null));
        ledger.reconcile(&[("p".into(), "h".into())]);
        assert_eq!(ledger.pairing_state("q"), Some(PairingState::Revoked));
        ledger.prune(now_ms() + RETENTION_MS + 1);
        assert_eq!(ledger.key_state("p", "tomb"), None, "a tombstone is pruned after the window");
        assert_eq!(ledger.key_state("p", "run"), Some(KeyState::Running));
        assert_eq!(ledger.pairing_state("q"), Some(PairingState::Revoked));
        assert!(matches!(ledger.admit("q", "hq", true, "new"), Admit::Refused(_)));
    }

    #[test]
    fn ack_deletes_an_applied_key_only() {
        let (_dir, ledger) = open();
        assert!(matches!(ledger.admit("p", "h", true, "k"), Admit::Run));
        assert!(!ledger.ack("p", "k"), "a running key is kept");
        ledger.complete("p", "k", Err("boom".into()));
        assert!(matches!(ledger.admit("p", "h", true, "k"), Admit::Replay(Err(e)) if e == "boom"));
        assert!(ledger.ack("p", "k"));
        assert_eq!(ledger.key_state("p", "k"), None);
    }
}
