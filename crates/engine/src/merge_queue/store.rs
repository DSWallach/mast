//! SQLite store for `merge-queue.sqlite3`. The pattern (user_version, WAL,
//! `synchronous=FULL`, refuse a newer version) follows `build_jobs/store.rs`.
//!
//! # Schema (version 3)
//!
//! ```text
//! requests(seq PK AUTOINCREMENT, id UNIQUE, repo, target_ref, work_item_id, tested_sha, state,
//!          data JSON)                              -- the whole LandRequest
//! completion_attempts(operation_id PK, request_id)
//! landings(request_id PK, work_item_id, landed_at, data JSON)   -- the whole LandedRecord
//! autoland_arm(project_id, lead, PK(project_id, lead), data JSON)  -- see `autoland`
//! autoland_strikes(attempt_id PK, project_id, lead)               -- one row per counted strike
//! ```
//!
//! A partial unique index allows one `building` or `awaiting_review` row per
//! `(repo, target_ref)`: "one land at a time per target" is a database
//! invariant, not only a pipeline rule. The columns beside `data` exist for the
//! queries and are written from the same value.

use super::{LandRequest, LandedRecord, MergeQueueError};
use rusqlite::{Connection, OptionalExtension, params};
use serde::de::DeserializeOwned;
use std::{path::Path, sync::Mutex};

const SCHEMA_VERSION: i64 = 3;

fn store_error(error: impl std::fmt::Display) -> MergeQueueError {
    MergeQueueError::Store(error.to_string())
}

pub(super) struct Store(Mutex<Connection>);

/// SQLite fsync and its connection mutex must not pin a Tokio core thread.
fn blocking<T>(work: impl FnOnce() -> T) -> T {
    if tokio::runtime::Handle::try_current()
        .is_ok_and(|h| h.runtime_flavor() == tokio::runtime::RuntimeFlavor::MultiThread)
    {
        tokio::task::block_in_place(work)
    } else {
        work()
    }
}

fn decode<T: DeserializeOwned>(text: String) -> Result<T, MergeQueueError> {
    serde_json::from_str(&text).map_err(store_error)
}

impl Store {
    pub fn open(root: &Path) -> Result<Self, MergeQueueError> {
        blocking(|| {
            let mut c = Connection::open(root.join("merge-queue.sqlite3")).map_err(store_error)?;
            let version: i64 = c
                .pragma_query_value(None, "user_version", |r| r.get(0))
                .map_err(store_error)?;
            if version > SCHEMA_VERSION {
                return Err(MergeQueueError::Store(
                    "This merge queue database was written by a newer Mast version".into(),
                ));
            }
            c.pragma_update(None, "journal_mode", "WAL")
                .map_err(store_error)?;
            c.pragma_update(None, "synchronous", "FULL")
                .map_err(store_error)?;
            let tx = c.transaction().map_err(store_error)?;
            tx.execute_batch(
                "CREATE TABLE IF NOT EXISTS requests(
                   seq INTEGER PRIMARY KEY AUTOINCREMENT, id TEXT NOT NULL UNIQUE,
                   repo TEXT NOT NULL, target_ref TEXT NOT NULL, work_item_id TEXT NOT NULL,
                   tested_sha TEXT NOT NULL, state TEXT NOT NULL, data TEXT NOT NULL);
                 CREATE UNIQUE INDEX IF NOT EXISTS requests_lane_owner ON requests(repo, target_ref)
                   WHERE state IN ('building','awaiting_review');
                 CREATE INDEX IF NOT EXISTS requests_lane ON requests(repo, target_ref, state, seq);
                 CREATE INDEX IF NOT EXISTS requests_item ON requests(work_item_id, seq);
                 CREATE TABLE IF NOT EXISTS landings(
                   request_id TEXT PRIMARY KEY, work_item_id TEXT NOT NULL,
                   landed_at INTEGER NOT NULL, data TEXT NOT NULL);
                 CREATE INDEX IF NOT EXISTS landings_item ON landings(work_item_id, landed_at);
                 CREATE TABLE IF NOT EXISTS doc_apply_pending(
                   request_id TEXT PRIMARY KEY, data TEXT NOT NULL);
                 CREATE TABLE IF NOT EXISTS completion_attempts(
                   operation_id TEXT PRIMARY KEY, request_id TEXT NOT NULL);
                 CREATE TABLE IF NOT EXISTS autoland_arm(
                   project_id TEXT NOT NULL, lead TEXT NOT NULL, data TEXT NOT NULL,
                   PRIMARY KEY(project_id, lead));
                 CREATE TABLE IF NOT EXISTS autoland_strikes(
                   attempt_id TEXT PRIMARY KEY, project_id TEXT NOT NULL, lead TEXT NOT NULL);
                 PRAGMA user_version=3;",
            )
            .map_err(store_error)?;
            tx.commit().map_err(store_error)?;
            Ok(Self(Mutex::new(c)))
        })
    }

    fn with<T>(
        &self,
        work: impl FnOnce(&mut Connection) -> rusqlite::Result<T>,
    ) -> Result<T, MergeQueueError> {
        blocking(|| {
            let mut c = self.0.lock().map_err(store_error)?;
            work(&mut c).map_err(store_error)
        })
    }

    /// Insert a new request and give it its queue position.
    pub fn insert(
        &self,
        request: &mut LandRequest,
        completion_op: Option<&str>,
    ) -> Result<(), MergeQueueError> {
        let mut value = serde_json::to_value(&*request).map_err(store_error)?;
        let seq = self.with(|c| {
            let tx = c.transaction()?;
            tx.execute(
                "INSERT INTO requests(id, repo, target_ref, work_item_id, tested_sha, state, data)
                 VALUES(?1,?2,?3,?4,?5,?6,'')",
                params![
                    request.id,
                    request.repo,
                    request.target_ref,
                    request.work_item_id,
                    request.tested_sha,
                    request.state.as_str()
                ],
            )?;
            let seq = tx.last_insert_rowid();
            value["seq"] = seq.into();
            tx.execute(
                "UPDATE requests SET data=?2 WHERE seq=?1",
                params![seq, value.to_string()],
            )?;
            if let Some(operation_id) = completion_op {
                Self::bind_completion(&tx, operation_id, &request.id)?;
            }
            tx.commit()?;
            Ok(seq)
        })?;
        request.seq = seq;
        Ok(())
    }

    pub fn for_completion(
        &self,
        operation_id: &str,
    ) -> Result<Option<LandRequest>, MergeQueueError> {
        self.with(|c| {
            c.query_row(
                "SELECT requests.data FROM completion_attempts
                   JOIN requests ON requests.id=completion_attempts.request_id
                   WHERE completion_attempts.operation_id=?1",
                [operation_id],
                |row| row.get::<_, String>(0),
            )
            .optional()
        })?
        .map(decode)
        .transpose()
    }

    /// Bind a legacy operation without changing any evidence on its request.
    pub fn adopt_completion(
        &self,
        operation_id: &str,
        request_id: &str,
    ) -> Result<(), MergeQueueError> {
        self.with(|c| Self::bind_completion(c, operation_id, request_id))
    }

    fn bind_completion(
        c: &Connection,
        operation_id: &str,
        request_id: &str,
    ) -> rusqlite::Result<()> {
        c.execute(
            "INSERT INTO completion_attempts(operation_id, request_id) VALUES(?1,?2)",
            [operation_id, request_id],
        )?;
        Ok(())
    }

    /// Whether anything has landed on `target_ref`.
    pub fn has_landed(&self, repo: &str, target_ref: &str) -> Result<bool, MergeQueueError> {
        self.with(|c| {
            c.query_row(
                "SELECT EXISTS(SELECT 1 FROM requests
                   WHERE repo=?1 AND target_ref=?2 AND state='landed')",
                [repo, target_ref],
                |r| r.get(0),
            )
        })
    }

    pub fn save(&self, request: &LandRequest) -> Result<(), MergeQueueError> {
        let data = serde_json::to_string(request).map_err(store_error)?;
        self.with(|c| {
            c.execute(
                "UPDATE requests SET state=?2, data=?3 WHERE id=?1",
                params![request.id, request.state.as_str(), data],
            )
            .map(|_| ())
        })
    }

    /// Save a landed request and its landing record in one transaction, so the
    /// landed signal never disagrees with the request.
    pub fn save_landed(
        &self,
        request: &LandRequest,
        landing: &LandedRecord,
    ) -> Result<(), MergeQueueError> {
        let data = serde_json::to_string(request).map_err(store_error)?;
        let record = serde_json::to_string(landing).map_err(store_error)?;
        self.with(|c| {
            let tx = c.transaction()?;
            tx.execute(
                "UPDATE requests SET state=?2, data=?3 WHERE id=?1",
                params![request.id, request.state.as_str(), data],
            )?;
            tx.execute(
                "INSERT OR REPLACE INTO landings(request_id, work_item_id, landed_at, data)
                 VALUES(?1,?2,?3,?4)",
                params![
                    landing.request_id,
                    landing.work_item_id,
                    landing.landed_at,
                    record
                ],
            )?;
            // The land's doc-apply marker is part of the land itself: it is
            // there or the land is not, and it stays until the owed rows are
            // persisted (or a restart finds it and applies them again).
            tx.execute(
                "INSERT OR REPLACE INTO doc_apply_pending(request_id, data) VALUES(?1,?2)",
                params![landing.request_id, record],
            )?;
            tx.commit()
        })
    }

    /// Lands whose document debt has not been recorded yet, in landing
    /// order (the order the markers were saved). A marker that does not parse
    /// is logged and deleted: it can never be applied.
    pub fn pending_doc_applies(&self) -> Result<Vec<LandedRecord>, MergeQueueError> {
        self.with(|c| {
            let rows: Vec<(String, String)> = {
                let mut stmt = c.prepare("SELECT request_id, data FROM doc_apply_pending ORDER BY rowid")?;
                stmt.query_map([], |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?)))?
                    .collect::<rusqlite::Result<_>>()?
            };
            let mut out = Vec::new();
            for (request_id, data) in rows {
                match serde_json::from_str::<LandedRecord>(&data) {
                    Ok(record) => out.push(record),
                    Err(error) => {
                        tracing::error!(request = %request_id, %error, "merge queue: dropping a pending doc apply that does not parse");
                        c.execute("DELETE FROM doc_apply_pending WHERE request_id=?1", [&request_id])?;
                    }
                }
            }
            Ok(out)
        })
    }

    pub fn clear_doc_apply(&self, request_id: &str) -> Result<(), MergeQueueError> {
        self.with(|c| {
            c.execute("DELETE FROM doc_apply_pending WHERE request_id=?1", [request_id])
                .map(|_| ())
        })
    }

    pub fn get(&self, id: &str) -> Result<Option<LandRequest>, MergeQueueError> {
        self.with(|c| {
            c.query_row("SELECT data FROM requests WHERE id=?1", [id], |r| {
                r.get::<_, String>(0)
            })
            .optional()
        })?
        .map(decode)
        .transpose()
    }

    fn rows<T: DeserializeOwned>(
        &self,
        sql: &str,
        values: &[&str],
    ) -> Result<Vec<T>, MergeQueueError> {
        let texts = self.with(|c| {
            let mut statement = c.prepare(sql)?;
            let rows = statement.query_map(rusqlite::params_from_iter(values), |r| {
                r.get::<_, String>(0)
            })?;
            rows.collect::<rusqlite::Result<Vec<_>>>()
        })?;
        texts.into_iter().map(decode).collect()
    }

    /// Every request, oldest first.
    pub fn all(&self) -> Result<Vec<LandRequest>, MergeQueueError> {
        self.rows("SELECT data FROM requests ORDER BY seq", &[])
    }

    /// The newest request with the same lane, work item and tested commit.
    pub fn latest_matching(
        &self,
        repo: &str,
        target_ref: &str,
        work_item_id: &str,
        tested_sha: &str,
    ) -> Result<Option<LandRequest>, MergeQueueError> {
        Ok(self
            .rows(
                "SELECT data FROM requests WHERE repo=?1 AND target_ref=?2 AND work_item_id=?3
                   AND tested_sha=?4 ORDER BY seq DESC LIMIT 1",
                &[repo, target_ref, work_item_id, tested_sha],
            )?
            .pop())
    }

    /// V1 recorded attempts in queue order. With history on more than one
    /// lane, it cannot prove which lane the original completion chose.
    pub fn completion_origin(
        &self,
        repo: &str,
        target_ref: &str,
        work_item_id: &str,
        tested_sha: &str,
    ) -> Result<Option<LandRequest>, MergeQueueError> {
        let row = self.with(|c| {
            c.query_row(
                "SELECT data, EXISTS (
                    SELECT 1 FROM requests
                     WHERE work_item_id=?3 AND tested_sha=?4 AND (repo<>?1 OR target_ref<>?2)
                 ) FROM requests WHERE work_item_id=?3 AND tested_sha=?4 ORDER BY seq LIMIT 1",
                params![repo, target_ref, work_item_id, tested_sha],
                |row| Ok((row.get::<_, String>(0)?, row.get::<_, bool>(1)?)),
            )
            .optional()
        })?;
        match row {
            Some((_, true)) => Err(MergeQueueError::Invalid(
                "automatic landing cannot establish a legacy origin on the resolved lane".into(),
            )),
            Some((data, false)) => decode(data).map(Some),
            None => Ok(None),
        }
    }

    /// The request a lane works on now: the active one, else the oldest queued.
    pub fn lane_head(
        &self,
        repo: &str,
        target_ref: &str,
    ) -> Result<Option<LandRequest>, MergeQueueError> {
        Ok(self
            .rows(
                "SELECT data FROM requests WHERE repo=?1 AND target_ref=?2
                   AND state IN ('queued','building','awaiting_review')
                 ORDER BY (state='queued'), seq LIMIT 1",
                &[repo, target_ref],
            )?
            .pop())
    }

    /// Every `(repo, target_ref)` with unfinished requests, oldest work first.
    pub fn open_lanes(&self) -> Result<Vec<(String, String)>, MergeQueueError> {
        self.with(|c| {
            let mut statement = c.prepare(
                "SELECT repo, target_ref FROM requests
                  WHERE state IN ('queued','building','awaiting_review')
                  GROUP BY repo, target_ref ORDER BY MIN(seq)",
            )?;
            let rows = statement.query_map([], |r| Ok((r.get(0)?, r.get(1)?)))?;
            rows.collect()
        })
    }

    /// Landings of one work item, newest first.
    pub fn landings(&self, work_item_id: &str) -> Result<Vec<LandedRecord>, MergeQueueError> {
        self.rows(
            "SELECT data FROM landings WHERE work_item_id=?1 ORDER BY landed_at DESC, rowid DESC",
            &[work_item_id],
        )
    }

    /// The arm record of one lane, if it was ever armed.
    pub fn arm(
        &self,
        project_id: &str,
        lead: &str,
    ) -> Result<Option<super::autoland::ArmRecord>, MergeQueueError> {
        self.with(|c| {
            c.query_row(
                "SELECT data FROM autoland_arm WHERE project_id=?1 AND lead=?2",
                [project_id, lead],
                |r| r.get::<_, String>(0),
            )
            .optional()
        })?
        .map(decode)
        .transpose()
    }

    /// Every arm record: the driver reads them to know which lanes to step.
    pub fn arms(&self) -> Result<Vec<super::autoland::ArmRecord>, MergeQueueError> {
        self.rows("SELECT data FROM autoland_arm ORDER BY project_id, lead", &[])
    }

    /// Write an arm record. `expected_generation` is the `arm_generation` the
    /// caller read (`None` for a lane never armed); a record changed since is
    /// not overwritten, so two writers cannot interleave an arm and a disarm.
    pub fn save_arm(
        &self,
        record: &super::autoland::ArmRecord,
        expected_generation: Option<u64>,
    ) -> Result<bool, MergeQueueError> {
        let data = serde_json::to_string(record).map_err(store_error)?;
        self.with(|c| {
            let tx = c.transaction()?;
            let current: Option<String> = tx
                .query_row(
                    "SELECT data FROM autoland_arm WHERE project_id=?1 AND lead=?2",
                    [&record.project_id, &record.lead],
                    |r| r.get(0),
                )
                .optional()?;
            let current_generation = current
                .as_deref()
                .and_then(|text| serde_json::from_str::<super::autoland::ArmRecord>(text).ok())
                .map(|arm| arm.arm_generation);
            if current.is_some() != expected_generation.is_some()
                || current_generation != expected_generation
            {
                return Ok(false);
            }
            tx.execute(
                "INSERT INTO autoland_arm(project_id, lead, data) VALUES(?1,?2,?3)
                 ON CONFLICT(project_id, lead) DO UPDATE SET data=excluded.data",
                params![record.project_id, record.lead, data],
            )?;
            tx.commit()?;
            Ok(true)
        })
    }

    /// Count one strike for an attempt, once. Returns the lane's consecutive
    /// strikes after the write and whether this attempt was new. Atomic with
    /// the arm record, so a replay never counts twice and the third strike
    /// disarms in the same transaction.
    pub fn add_strike(
        &self,
        attempt_id: &str,
        project_id: &str,
        lead: &str,
        limit: u32,
    ) -> Result<(u32, bool), MergeQueueError> {
        self.with(|c| {
            let tx = c.transaction()?;
            let new = tx.execute(
                "INSERT OR IGNORE INTO autoland_strikes(attempt_id, project_id, lead)
                 VALUES(?1,?2,?3)",
                [attempt_id, project_id, lead],
            )? == 1;
            let data: Option<String> = tx
                .query_row(
                    "SELECT data FROM autoland_arm WHERE project_id=?1 AND lead=?2",
                    [project_id, lead],
                    |r| r.get(0),
                )
                .optional()?;
            let mut strikes = 0;
            if let Some(mut arm) = data
                .as_deref()
                .and_then(|text| serde_json::from_str::<super::autoland::ArmRecord>(text).ok())
            {
                if new {
                    arm.strikes += 1;
                    if arm.strikes >= limit && arm.armed {
                        arm.armed = false;
                        arm.arm_generation += 1;
                        arm.disarm_reason = Some("three consecutive failed auto-lands".into());
                    }
                    tx.execute(
                        "UPDATE autoland_arm SET data=?3 WHERE project_id=?1 AND lead=?2",
                        params![project_id, lead, serde_json::to_string(&arm).unwrap_or_default()],
                    )?;
                }
                strikes = arm.strikes;
            }
            tx.commit()?;
            Ok((strikes, new))
        })
    }

    /// A landed auto request clears the lane's strikes. Idempotent.
    pub fn clear_strikes(&self, project_id: &str, lead: &str) -> Result<(), MergeQueueError> {
        self.with(|c| {
            let tx = c.transaction()?;
            let data: Option<String> = tx
                .query_row(
                    "SELECT data FROM autoland_arm WHERE project_id=?1 AND lead=?2",
                    [project_id, lead],
                    |r| r.get(0),
                )
                .optional()?;
            if let Some(mut arm) = data
                .as_deref()
                .and_then(|text| serde_json::from_str::<super::autoland::ArmRecord>(text).ok())
                && arm.strikes != 0
            {
                arm.strikes = 0;
                tx.execute(
                    "UPDATE autoland_arm SET data=?3 WHERE project_id=?1 AND lead=?2",
                    params![project_id, lead, serde_json::to_string(&arm).unwrap_or_default()],
                )?;
            }
            tx.commit()
        })
    }

    /// The oldest unfinished `auto` request of a lane, whatever sits ahead of it.
    pub fn first_auto(
        &self,
        repo: &str,
        target_ref: &str,
    ) -> Result<Option<LandRequest>, MergeQueueError> {
        Ok(self
            .rows::<LandRequest>(
                "SELECT data FROM requests WHERE repo=?1 AND target_ref=?2
                   AND state IN ('queued','building','awaiting_review')
                 ORDER BY (state='queued'), seq",
                &[repo, target_ref],
            )?
            .into_iter()
            .find(|request| request.auto))
    }
}
