//! `DocsStore` — local SQLite persistence for doc snapshots and the
//! processed-command ledger (ARCHITECTURE §2 command plane: entries are marked
//! processed BEFORE execution so a crash can never double-execute a command).

use std::collections::HashSet;
use std::path::Path;
use std::sync::{Mutex, MutexGuard, PoisonError};
use std::time::{SystemTime, UNIX_EPOCH};

use rusqlite::{Connection, OptionalExtension, params};

/// Errors surfaced by [`DocsStore`].
#[derive(Debug, thiserror::Error)]
pub enum StoreError {
    #[error("sqlite: {0}")]
    Sqlite(#[from] rusqlite::Error),
    #[error("io: {0}")]
    Io(#[from] std::io::Error),
}

/// Synchronous command/doc callbacks still need commit-before-send semantics.
/// Relinquish a multithread runtime's core BEFORE either SQLite or its mutex
/// can block; moving only the snapshot writer leaves these contenders fatal.
fn store_blocking<T>(f: impl FnOnce() -> T) -> T {
    if tokio::runtime::Handle::try_current()
        .is_ok_and(|h| h.runtime_flavor() == tokio::runtime::RuntimeFlavor::MultiThread)
    {
        tokio::task::block_in_place(f)
    } else {
        f()
    }
}

/// Ordered, append-only migrations. Each entry runs once inside a transaction;
/// `schema_migrations` records what has been applied.
const MIGRATIONS: &[&str] = &[
    // v1 — snapshots + processed-command ledger
    "CREATE TABLE snapshots (
        doc_id   TEXT PRIMARY KEY,
        bytes    BLOB NOT NULL,
        saved_at INTEGER NOT NULL
     ) STRICT;
     CREATE TABLE processed_commands (
        command_id   TEXT PRIMARY KEY,
        processed_at INTEGER NOT NULL
     ) STRICT;",
    // v2 — chat2 room cursor + doc epoch (docs/chat2-sync.md C2). The cursor
    // is persisted in the SAME transaction as the snapshot bytes, so content
    // and cursor cannot diverge (restored backups / copied devices simply
    // redownload from their honest cursor). `epoch` marks rebuild lineage
    // (M1/M3): 2 = thin chat2 rebuild; NULL/0 = pre-migration s2 doc.
    "ALTER TABLE snapshots ADD COLUMN cursor INTEGER;
     ALTER TABLE snapshots ADD COLUMN epoch INTEGER;",
    // v3 — publication survives actor eviction and process restart.
    "CREATE TABLE chat_outbox (
        ordinal INTEGER PRIMARY KEY AUTOINCREMENT,
        doc_id TEXT NOT NULL,
        batch_id TEXT NOT NULL UNIQUE,
        bytes BLOB NOT NULL,
        needs_checkpoint INTEGER NOT NULL DEFAULT 0
     ) STRICT;
     CREATE INDEX chat_outbox_doc ON chat_outbox(doc_id,ordinal);
     CREATE TABLE chat_outbox_initialized (doc_id TEXT PRIMARY KEY) STRICT;",
    // Older cursors may have advanced over parked imports. Trust only writes
    // made by the causal-aware persister, not every legacy epoch-2 snapshot.
    "ALTER TABLE snapshots ADD COLUMN cursor_verified INTEGER NOT NULL DEFAULT 0;",
    // A submit claim and the processed command mark commit together before
    // the provider request can start. A held command remains pending.
    "CREATE TABLE quota_attempts (
        attempt_id TEXT PRIMARY KEY,
        operation_id TEXT NOT NULL,
        chat_id TEXT NOT NULL,
        claimed INTEGER NOT NULL CHECK (claimed IN (0, 1)),
        receipt TEXT NOT NULL
     ) STRICT;",
    "CREATE INDEX quota_attempts_held ON quota_attempts(chat_id) WHERE claimed=0;
     CREATE TABLE quota_operations (
        chat_id TEXT NOT NULL,
        message_id TEXT NOT NULL,
        operation_id TEXT NOT NULL,
        PRIMARY KEY (chat_id, message_id)
     ) STRICT;",
];

/// Stable delivery identities and a redacted broker receipt.
pub struct QuotaAttemptRecord<'a> {
    pub attempt_id: &'a str,
    pub operation_id: &'a str,
    pub chat_id: &'a str,
    pub receipt: &'a str,
}

/// What a quota write did. A refusal is either a replay of an attempt that was
/// already claimed, or an attempt id reused for another operation or chat.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum QuotaWrite {
    Written,
    AlreadyClaimed,
    Mismatch,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum QuotaAttemptState {
    Held,
    Claimed,
}

/// Version stamp of one snapshot row; see [`DocsStore::snapshot_stamp`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SnapshotStamp {
    pub saved_at: i64,
    pub len: i64,
    pub cursor: i64,
    pub epoch: i64,
}

/// SQLite-backed store under a data directory (`{data_dir}/docs.sqlite3`).
///
/// Holds warm-open doc snapshots (the DO room is authoritative; these make
/// cold starts instant and offline restarts possible) and the command ledger
/// that gives command execution mark-BEFORE-execute idempotence.
pub struct DocsStore {
    conn: Mutex<Connection>,
    failed_publications: Mutex<HashSet<String>>,
    /// Snapshot jobs wait here asynchronously before entering the blocking pool.
    pub snapshot_writer: std::sync::Arc<tokio::sync::Mutex<()>>,
    data_dir: std::path::PathBuf,
}

impl DocsStore {
    /// Open (creating directory, database, and schema as needed).
    pub fn open(data_dir: impl AsRef<Path>) -> Result<Self, StoreError> {
        let data_dir = data_dir.as_ref();
        std::fs::create_dir_all(data_dir)?;
        let mut conn = Connection::open(data_dir.join("docs.sqlite3"))?;
        conn.pragma_update(None, "journal_mode", "WAL")?;
        conn.pragma_update(None, "synchronous", "NORMAL")?;
        conn.busy_timeout(std::time::Duration::from_secs(5))?;
        migrate(&mut conn)?;
        Ok(Self {
            conn: Mutex::new(conn),
            failed_publications: Mutex::new(HashSet::new()),
            snapshot_writer: std::sync::Arc::new(tokio::sync::Mutex::new(())),
            data_dir: data_dir.to_path_buf(),
        })
    }

    /// The directory this store was opened against (holds `docs.sqlite3`).
    /// Lets callers that already hold a store (rather than the original
    /// `data_dir` string) place their own sidecar files alongside it without
    /// plumbing a second path through every constructor.
    pub fn root(&self) -> &Path {
        &self.data_dir
    }

    /// Insert before sending. Stable IDs make crash-after-ACK replay idempotent.
    pub fn enqueue_chat_update(
        &self,
        doc_id: &str,
        batch_id: &str,
        bytes: &[u8],
    ) -> Result<(), StoreError> {
        store_blocking(|| self.enqueue_chat_update_blocking(doc_id, batch_id, bytes))
    }

    fn enqueue_chat_update_blocking(
        &self,
        doc_id: &str,
        batch_id: &str,
        bytes: &[u8],
    ) -> Result<(), StoreError> {
        let result = self.conn().execute(
            "INSERT OR IGNORE INTO chat_outbox(doc_id,batch_id,bytes) VALUES (?1,?2,?3)",
            params![doc_id, batch_id, bytes],
        );
        if result.is_err() {
            self.failed_publications
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .insert(doc_id.to_string());
        }
        result?;
        Ok(())
    }

    pub fn pending_chat_updates(&self, doc_id: &str) -> Result<Vec<(String, Vec<u8>)>, StoreError> {
        store_blocking(|| self.pending_chat_updates_blocking(doc_id))
    }

    fn pending_chat_updates_blocking(
        &self,
        doc_id: &str,
    ) -> Result<Vec<(String, Vec<u8>)>, StoreError> {
        let conn = self.conn();
        let mut stmt = conn
            .prepare("SELECT batch_id,bytes FROM chat_outbox WHERE doc_id=?1 ORDER BY ordinal")?;
        Ok(stmt
            .query_map(params![doc_id], |r| Ok((r.get(0)?, r.get(1)?)))?
            .collect::<Result<_, _>>()?)
    }

    pub fn reject_chat_update(&self, doc_id: &str, batch_id: &str) -> Result<(), StoreError> {
        store_blocking(|| self.reject_chat_update_blocking(doc_id, batch_id))
    }

    fn reject_chat_update_blocking(&self, doc_id: &str, batch_id: &str) -> Result<(), StoreError> {
        self.conn().execute(
            "UPDATE chat_outbox SET needs_checkpoint=1 WHERE doc_id=?1 AND batch_id=?2",
            params![doc_id, batch_id],
        )?;
        Ok(())
    }

    pub fn rejected_chat_updates(
        &self,
        doc_id: &str,
    ) -> Result<Vec<(String, Vec<u8>)>, StoreError> {
        store_blocking(|| self.rejected_chat_updates_blocking(doc_id))
    }

    fn rejected_chat_updates_blocking(
        &self,
        doc_id: &str,
    ) -> Result<Vec<(String, Vec<u8>)>, StoreError> {
        let conn = self.conn();
        let mut stmt = conn.prepare("SELECT batch_id,bytes FROM chat_outbox WHERE doc_id=?1 AND needs_checkpoint=1 ORDER BY ordinal")?;
        Ok(stmt
            .query_map(params![doc_id], |r| Ok((r.get(0)?, r.get(1)?)))?
            .collect::<Result<_, _>>()?)
    }

    pub fn acknowledge_chat_update(&self, doc_id: &str, batch_id: &str) -> Result<(), StoreError> {
        store_blocking(|| self.acknowledge_chat_update_blocking(doc_id, batch_id))
    }

    fn acknowledge_chat_update_blocking(
        &self,
        doc_id: &str,
        batch_id: &str,
    ) -> Result<(), StoreError> {
        self.conn().execute(
            "DELETE FROM chat_outbox WHERE doc_id=?1 AND batch_id=?2",
            params![doc_id, batch_id],
        )?;
        Ok(())
    }

    pub fn chat_outbox_initialized(&self, doc_id: &str) -> Result<bool, StoreError> {
        store_blocking(|| self.chat_outbox_initialized_blocking(doc_id))
    }

    fn chat_outbox_initialized_blocking(&self, doc_id: &str) -> Result<bool, StoreError> {
        Ok(self
            .conn()
            .query_row(
                "SELECT 1 FROM chat_outbox_initialized WHERE doc_id=?1",
                params![doc_id],
                |_| Ok(()),
            )
            .optional()?
            .is_some())
    }

    /// Upgrade legacy snapshots (including orphaned local history) once. The
    /// marker and complete replay obligation commit together; never reset cursors.
    pub fn initialize_chat_outbox(
        &self,
        doc_id: &str,
        updates: &[Vec<u8>],
    ) -> Result<(), StoreError> {
        store_blocking(|| self.initialize_chat_outbox_blocking(doc_id, updates))
    }

    fn initialize_chat_outbox_blocking(
        &self,
        doc_id: &str,
        updates: &[Vec<u8>],
    ) -> Result<(), StoreError> {
        let mut conn = self.conn();
        let tx = conn.transaction()?;
        if tx.execute(
            "INSERT OR IGNORE INTO chat_outbox_initialized(doc_id) VALUES (?1)",
            params![doc_id],
        )? != 0
        {
            for bytes in updates {
                tx.execute(
                    "INSERT INTO chat_outbox(doc_id,batch_id,bytes) VALUES (?1,?2,?3)",
                    params![doc_id, uuid::Uuid::new_v4().to_string(), bytes],
                )?;
            }
        }
        tx.commit()?;
        Ok(())
    }

    /// Latest saved snapshot for `doc_id`, if any.
    pub fn load_snapshot(&self, doc_id: &str) -> Result<Option<Vec<u8>>, StoreError> {
        store_blocking(|| self.load_snapshot_blocking(doc_id))
    }

    fn load_snapshot_blocking(&self, doc_id: &str) -> Result<Option<Vec<u8>>, StoreError> {
        let bytes = self
            .conn()
            .query_row(
                "SELECT bytes FROM snapshots WHERE doc_id = ?1",
                params![doc_id],
                |row| row.get(0),
            )
            .optional()?;
        Ok(bytes)
    }

    /// Save (upsert) the snapshot for `doc_id`.
    pub fn save_snapshot(&self, doc_id: &str, bytes: &[u8]) -> Result<(), StoreError> {
        store_blocking(|| self.save_snapshot_blocking(doc_id, bytes))
    }

    fn save_snapshot_blocking(&self, doc_id: &str, bytes: &[u8]) -> Result<(), StoreError> {
        let mut conn = self.conn();
        let tx = conn.transaction()?;
        tx.execute(
            "INSERT INTO snapshots (doc_id, bytes, saved_at) VALUES (?1, ?2, ?3)
             ON CONFLICT(doc_id) DO UPDATE SET bytes = excluded.bytes, saved_at = excluded.saved_at",
            params![doc_id, bytes, now_ms()],
        )?;
        self.invalidate_failed_publication(&tx, doc_id)?;
        tx.commit()?;
        Ok(())
    }

    /// Save a snapshot and claim `processed` ledger ids in ONE transaction,
    /// so the ledger can never record an operation whose effect is not in the
    /// durable snapshot (and vice versa). Used by the Work Outline replay
    /// ledger: its writes live in the registry snapshot.
    pub fn save_snapshot_marking_processed(
        &self,
        doc_id: &str,
        bytes: &[u8],
        processed: &[String],
    ) -> Result<(), StoreError> {
        store_blocking(|| {
            let mut conn = self.conn();
            let tx = conn.transaction()?;
            let now = now_ms();
            tx.execute(
                "INSERT INTO snapshots (doc_id, bytes, saved_at) VALUES (?1, ?2, ?3)
                 ON CONFLICT(doc_id) DO UPDATE SET bytes = excluded.bytes, saved_at = excluded.saved_at",
                params![doc_id, bytes, now],
            )?;
            self.invalidate_failed_publication(&tx, doc_id)?;
            for id in processed {
                tx.execute(
                    "INSERT OR IGNORE INTO processed_commands (command_id, processed_at) VALUES (?1, ?2)",
                    params![id, now],
                )?;
            }
            tx.commit()?;
            Ok(())
        })
    }

    /// Save the snapshot together with its chat2 room cursor and doc epoch —
    /// ONE transaction, so bytes and cursor can never disagree (the C2 rule;
    /// a divergent pair is exactly the restored-backup redownload bug).
    pub fn save_snapshot_with_cursor(
        &self,
        doc_id: &str,
        bytes: &[u8],
        cursor: u64,
        epoch: u32,
    ) -> Result<(), StoreError> {
        store_blocking(|| self.save_snapshot_with_cursor_blocking(doc_id, bytes, cursor, epoch))
    }

    fn save_snapshot_with_cursor_blocking(
        &self,
        doc_id: &str,
        bytes: &[u8],
        cursor: u64,
        epoch: u32,
    ) -> Result<(), StoreError> {
        let mut conn = self.conn();
        let tx = conn.transaction()?;
        tx.execute(
            "INSERT INTO snapshots (doc_id, bytes, saved_at, cursor, epoch) VALUES (?1, ?2, ?3, ?4, ?5)
             ON CONFLICT(doc_id) DO UPDATE SET bytes = excluded.bytes, saved_at = excluded.saved_at,
                 cursor = excluded.cursor, epoch = excluded.epoch, cursor_verified = 0",
            params![doc_id, bytes, now_ms(), cursor as i64, epoch as i64],
        )?;
        self.invalidate_failed_publication(&tx, doc_id)?;
        tx.commit()?;
        Ok(())
    }

    pub fn save_verified_snapshot_with_cursor(
        &self,
        doc_id: &str,
        bytes: &[u8],
        cursor: u64,
        epoch: u32,
    ) -> Result<(), StoreError> {
        store_blocking(|| {
            self.save_verified_snapshot_with_cursor_blocking(doc_id, bytes, cursor, epoch)
        })
    }

    fn save_verified_snapshot_with_cursor_blocking(
        &self,
        doc_id: &str,
        bytes: &[u8],
        cursor: u64,
        epoch: u32,
    ) -> Result<(), StoreError> {
        let mut conn = self.conn();
        let tx = conn.transaction()?;
        tx.execute(
            "INSERT INTO snapshots (doc_id, bytes, saved_at, cursor, epoch, cursor_verified) VALUES (?1, ?2, ?3, ?4, ?5, 1)
             ON CONFLICT(doc_id) DO UPDATE SET bytes = excluded.bytes, saved_at = excluded.saved_at,
                 cursor = excluded.cursor, epoch = excluded.epoch, cursor_verified = 1",
            params![doc_id, bytes, now_ms(), cursor as i64, epoch as i64],
        )?;
        self.invalidate_failed_publication(&tx, doc_id)?;
        tx.commit()?;
        Ok(())
    }

    pub fn snapshot_cursor(&self, doc_id: &str) -> Result<u64, StoreError> {
        store_blocking(|| {
            Ok(self
                .conn()
                .query_row(
                    "SELECT COALESCE(cursor, 0) FROM snapshots WHERE doc_id = ?1",
                    params![doc_id],
                    |row| row.get::<_, i64>(0),
                )
                .optional()?
                .unwrap_or(0) as u64)
        })
    }

    pub fn snapshot_cursor_verified(&self, doc_id: &str) -> Result<bool, StoreError> {
        store_blocking(|| self.snapshot_cursor_verified_blocking(doc_id))
    }

    fn snapshot_cursor_verified_blocking(&self, doc_id: &str) -> Result<bool, StoreError> {
        Ok(self
            .conn()
            .query_row(
                "SELECT cursor_verified FROM snapshots WHERE doc_id = ?1",
                params![doc_id],
                |row| row.get(0),
            )
            .optional()?
            .unwrap_or(false))
    }

    /// Snapshot + chat2 cursor + epoch. Pre-migration rows (or rows written
    /// by [`Self::save_snapshot`]) read back as `(bytes, 0, 0)`.
    pub fn load_snapshot_with_cursor(
        &self,
        doc_id: &str,
    ) -> Result<Option<(Vec<u8>, u64, u32)>, StoreError> {
        store_blocking(|| self.load_snapshot_with_cursor_blocking(doc_id))
    }

    fn load_snapshot_with_cursor_blocking(
        &self,
        doc_id: &str,
    ) -> Result<Option<(Vec<u8>, u64, u32)>, StoreError> {
        let row = self
            .conn()
            .query_row(
                "SELECT bytes, cursor, epoch FROM snapshots WHERE doc_id = ?1",
                params![doc_id],
                |row| {
                    Ok((
                        row.get::<_, Vec<u8>>(0)?,
                        row.get::<_, Option<i64>>(1)?.unwrap_or(0) as u64,
                        row.get::<_, Option<i64>>(2)?.unwrap_or(0) as u32,
                    ))
                },
            )
            .optional()?;
        Ok(row)
    }

    /// Delete the snapshot row for `doc_id` (destructive schema breaks: the
    /// legacy `workspace` row is dropped on open). Missing rows are a no-op.
    pub fn delete_snapshot(&self, doc_id: &str) -> Result<(), StoreError> {
        store_blocking(|| self.delete_snapshot_blocking(doc_id))
    }

    fn delete_snapshot_blocking(&self, doc_id: &str) -> Result<(), StoreError> {
        let mut conn = self.conn();
        let tx = conn.transaction()?;
        tx.execute("DELETE FROM snapshots WHERE doc_id = ?1", params![doc_id])?;
        tx.execute("DELETE FROM chat_outbox WHERE doc_id = ?1", params![doc_id])?;
        tx.execute(
            "DELETE FROM chat_outbox_initialized WHERE doc_id = ?1",
            params![doc_id],
        )?;
        tx.commit()?;
        Ok(())
    }

    /// A cheap version stamp of `doc_id`'s snapshot row (save time, byte
    /// length, cursor, epoch) without reading the blob. Any save rewrites
    /// `saved_at`, and a Loro snapshot that carries a change grows, so a
    /// caller can cache something decoded from the snapshot against it.
    pub fn snapshot_stamp(&self, doc_id: &str) -> Result<Option<SnapshotStamp>, StoreError> {
        store_blocking(|| {
            Ok(self
                .conn()
                .query_row(
                    "SELECT saved_at, length(bytes), COALESCE(cursor, 0), COALESCE(epoch, 0)
                     FROM snapshots WHERE doc_id = ?1",
                    params![doc_id],
                    |row| {
                        Ok(SnapshotStamp {
                            saved_at: row.get(0)?,
                            len: row.get(1)?,
                            cursor: row.get(2)?,
                            epoch: row.get(3)?,
                        })
                    },
                )
                .optional()?)
        })
    }

    /// Whether a snapshot row exists for `doc_id` — presence only, no blob read.
    pub fn has_snapshot(&self, doc_id: &str) -> Result<bool, StoreError> {
        store_blocking(|| self.has_snapshot_blocking(doc_id))
    }

    fn has_snapshot_blocking(&self, doc_id: &str) -> Result<bool, StoreError> {
        let hit = self
            .conn()
            .query_row(
                "SELECT 1 FROM snapshots WHERE doc_id = ?1",
                params![doc_id],
                |_| Ok(()),
            )
            .optional()?;
        Ok(hit.is_some())
    }

    /// Find a single durable claim in a bounded key range.
    pub fn processed_command_with_prefix(
        &self,
        prefix: &str,
    ) -> Result<Option<String>, StoreError> {
        store_blocking(|| {
            let upper = format!("{prefix}\u{10ffff}");
            self.conn().query_row(
                "SELECT command_id FROM processed_commands WHERE command_id >= ?1 AND command_id < ?2 ORDER BY command_id LIMIT 1",
                params![prefix, upper], |row| row.get(0),
            ).optional().map_err(Into::into)
        })
    }

    /// Find the keys in a bounded ledger range that still need finalization.
    pub fn unfinished_commands_with_prefix(&self, prefix: &str) -> Result<Vec<String>, StoreError> {
        store_blocking(|| {
            let upper = format!("{prefix}\u{10ffff}");
            let conn = self.conn();
            let mut stmt = conn.prepare(
                "SELECT request.command_id FROM processed_commands AS request
                 WHERE request.command_id >= ?1 AND request.command_id < ?2
                 AND NOT EXISTS (SELECT 1 FROM processed_commands AS terminal
                    WHERE terminal.command_id = 'terminal:' || request.command_id)",
            )?;
            let rows = stmt.query_map(params![prefix, upper], |row| row.get(0))?;
            Ok(rows.collect::<Result<Vec<_>, _>>()?)
        })
    }

    /// Claim an empty key range with one atomic insert. The suffix is the
    /// winning payload or transition. A terminal receipt uses the full
    /// winning key with a `terminal:` prefix.
    pub fn claim_processed_prefix(&self, prefix: &str, suffix: &str) -> Result<bool, StoreError> {
        store_blocking(|| {
            let upper = format!("{prefix}\u{10ffff}");
            let key = format!("{prefix}{suffix}");
            let changed = self.conn().execute(
                "INSERT INTO processed_commands (command_id, processed_at)
                 SELECT ?3, ?4 WHERE NOT EXISTS (SELECT 1 FROM processed_commands
                     WHERE command_id >= ?1 AND command_id < ?2)",
                params![prefix, upper, key, now_ms()],
            )?;
            Ok(changed > 0)
        })
    }

    /// The full command ledger — profile-import reads the source's claims so
    /// imported pending commands can never re-execute under the new profile.
    pub fn processed_commands(&self) -> Result<Vec<(String, i64)>, StoreError> {
        store_blocking(|| self.processed_commands_blocking())
    }

    fn processed_commands_blocking(&self) -> Result<Vec<(String, i64)>, StoreError> {
        let conn = self.conn();
        let mut stmt = conn.prepare("SELECT command_id, processed_at FROM processed_commands")?;
        let rows = stmt
            .query_map([], |row| Ok((row.get(0)?, row.get(1)?)))?
            .collect::<Result<Vec<_>, _>>()?;
        Ok(rows)
    }

    /// Merge foreign ledger claims (profile import). Existing claims win;
    /// returns how many rows were newly inserted.
    pub fn import_processed_commands(&self, rows: &[(String, i64)]) -> Result<usize, StoreError> {
        store_blocking(|| self.import_processed_commands_blocking(rows))
    }

    fn import_processed_commands_blocking(
        &self,
        rows: &[(String, i64)],
    ) -> Result<usize, StoreError> {
        let mut inserted = 0;
        let conn = self.conn();
        for (command_id, processed_at) in rows {
            inserted += conn.execute(
                "INSERT OR IGNORE INTO processed_commands (command_id, processed_at) VALUES (?1, ?2)",
                params![command_id, processed_at],
            )?;
        }
        Ok(inserted)
    }

    /// Whether `command_id` has already been claimed for execution.
    pub fn is_processed(&self, command_id: &str) -> Result<bool, StoreError> {
        store_blocking(|| self.is_processed_blocking(command_id))
    }

    fn is_processed_blocking(&self, command_id: &str) -> Result<bool, StoreError> {
        let hit = self
            .conn()
            .query_row(
                "SELECT 1 FROM processed_commands WHERE command_id = ?1",
                params![command_id],
                |_| Ok(()),
            )
            .optional()?;
        Ok(hit.is_some())
    }

    /// Claim `command_id` for execution — call BEFORE executing (ledger rule:
    /// a crash mid-execution must never re-run the command). Returns `true`
    /// if this call claimed it, `false` if it was already processed.
    pub fn mark_processed(&self, command_id: &str) -> Result<bool, StoreError> {
        store_blocking(|| self.mark_processed_blocking(command_id))
    }

    fn mark_processed_blocking(&self, command_id: &str) -> Result<bool, StoreError> {
        let changed = self.conn().execute(
            "INSERT OR IGNORE INTO processed_commands (command_id, processed_at) VALUES (?1, ?2)",
            params![command_id, now_ms()],
        )?;
        Ok(changed > 0)
    }

    /// Associate the message with the caller's Work Outline operation before
    /// queuing. All delivery retries for that message use this correlation.
    pub fn bind_quota_operation(
        &self,
        chat_id: &str,
        message_id: &str,
        operation_id: &str,
    ) -> Result<(), StoreError> {
        store_blocking(|| {
            self.conn().execute(
                "INSERT OR IGNORE INTO quota_operations (chat_id, message_id, operation_id) VALUES (?1, ?2, ?3)",
                params![chat_id, message_id, operation_id],
            )?;
            Ok(())
        })
    }

    pub fn quota_operation(
        &self,
        chat_id: &str,
        message_id: &str,
    ) -> Result<Option<String>, StoreError> {
        store_blocking(|| {
            self.conn()
                .query_row(
                    "SELECT operation_id FROM quota_operations WHERE chat_id=?1 AND message_id=?2",
                    params![chat_id, message_id],
                    |row| row.get(0),
                )
                .optional()
                .map_err(StoreError::from)
        })
    }

    /// Persist a hold without consuming the original delivery command. A
    /// claim or identity mismatch wins over a late hold.
    pub fn save_quota_hold(&self, attempt: &QuotaAttemptRecord<'_>) -> Result<bool, StoreError> {
        Ok(self.save_quota_hold_checked(attempt)? == QuotaWrite::Written)
    }

    /// [`Self::save_quota_hold`], saying why a hold was refused.
    pub fn save_quota_hold_checked(
        &self,
        attempt: &QuotaAttemptRecord<'_>,
    ) -> Result<QuotaWrite, StoreError> {
        store_blocking(|| {
            let conn = self.conn();
            let changed = conn.execute(
                "INSERT INTO quota_attempts (attempt_id, operation_id, chat_id, claimed, receipt)
                 VALUES (?1, ?2, ?3, 0, ?4)
                 ON CONFLICT(attempt_id) DO UPDATE SET receipt=excluded.receipt
                 WHERE quota_attempts.claimed=0
                   AND quota_attempts.operation_id=excluded.operation_id
                   AND quota_attempts.chat_id=excluded.chat_id",
                params![
                    attempt.attempt_id,
                    attempt.operation_id,
                    attempt.chat_id,
                    attempt.receipt
                ],
            )?;
            if changed == 1 {
                return Ok(QuotaWrite::Written);
            }
            Self::quota_refusal(&conn, attempt)
        })
    }

    /// Why a write left the row alone: the attempt id belongs to another
    /// operation or chat, or it is this attempt, already claimed.
    fn quota_refusal(
        conn: &Connection,
        attempt: &QuotaAttemptRecord<'_>,
    ) -> Result<QuotaWrite, StoreError> {
        let row = conn
            .query_row(
                "SELECT operation_id, chat_id FROM quota_attempts WHERE attempt_id=?1",
                [attempt.attempt_id],
                |row| Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?)),
            )
            .optional()?;
        Ok(match row {
            Some((operation, chat))
                if operation != attempt.operation_id || chat != attempt.chat_id =>
            {
                QuotaWrite::Mismatch
            }
            _ => QuotaWrite::AlreadyClaimed,
        })
    }

    /// Drop a held attempt whose command or queued message is gone. A claimed
    /// attempt is the record of a started submission and is never removed.
    pub fn discard_quota_hold(&self, attempt_id: &str) -> Result<bool, StoreError> {
        store_blocking(|| {
            let removed = self.conn().execute(
                "DELETE FROM quota_attempts WHERE attempt_id=?1 AND claimed=0",
                [attempt_id],
            )?;
            Ok(removed > 0)
        })
    }

    /// `(attempt id, chat id)` of every held attempt.
    pub fn quota_held_attempts(&self) -> Result<Vec<(String, String)>, StoreError> {
        store_blocking(|| {
            let conn = self.conn();
            let mut stmt =
                conn.prepare("SELECT attempt_id, chat_id FROM quota_attempts WHERE claimed=0")?;
            Ok(stmt
                .query_map([], |row| Ok((row.get(0)?, row.get(1)?)))?
                .collect::<Result<_, _>>()?)
        })
    }

    /// Drop every held attempt of a chat that was archived or left this host.
    pub fn discard_quota_holds_for_chat(&self, chat_id: &str) -> Result<usize, StoreError> {
        store_blocking(|| {
            Ok(self.conn().execute(
                "DELETE FROM quota_attempts WHERE chat_id=?1 AND claimed=0",
                [chat_id],
            )?)
        })
    }

    pub fn quota_attempt_state(
        &self,
        attempt_id: &str,
    ) -> Result<Option<QuotaAttemptState>, StoreError> {
        store_blocking(|| {
            self.conn()
                .query_row(
                    "SELECT claimed FROM quota_attempts WHERE attempt_id=?1",
                    [attempt_id],
                    |row| {
                        Ok(if row.get::<_, bool>(0)? {
                            QuotaAttemptState::Claimed
                        } else {
                            QuotaAttemptState::Held
                        })
                    },
                )
                .optional()
                .map_err(StoreError::from)
        })
    }

    pub fn has_held_quota_attempts(&self) -> Result<bool, StoreError> {
        store_blocking(|| {
            self.conn()
                .query_row(
                    "SELECT EXISTS (SELECT 1 FROM quota_attempts WHERE claimed=0)",
                    [],
                    |row| row.get(0),
                )
                .map_err(StoreError::from)
        })
    }

    /// Chats with work held on the provider that just reported headroom.
    /// With no provider, used at startup to recover persisted holds.
    pub fn quota_held_chats(&self, provider: Option<&str>) -> Result<Vec<String>, StoreError> {
        store_blocking(|| {
            let conn = self.conn();
            let mut stmt = conn.prepare(
                "SELECT DISTINCT chat_id FROM quota_attempts WHERE claimed=0
                 AND (?1 IS NULL OR CASE WHEN json_valid(receipt) THEN json_extract(receipt, '$.provider') END=?1)",
            )?;
            Ok(stmt
                .query_map([provider], |row| row.get(0))?
                .collect::<Result<_, _>>()?)
        })
    }

    /// The `(provider, source)` of every held attempt, as its receipt recorded
    /// them. A source with a hold keeps being probed, so its reset can wake it.
    pub fn quota_held_sources(&self) -> Result<Vec<(String, String)>, StoreError> {
        store_blocking(|| {
            let conn = self.conn();
            let mut stmt = conn.prepare(
                "SELECT DISTINCT provider, source FROM (
                     SELECT CASE WHEN json_valid(receipt) THEN json_extract(receipt, '$.provider') END AS provider,
                            CASE WHEN json_valid(receipt) THEN json_extract(receipt, '$.source') END AS source
                     FROM quota_attempts WHERE claimed=0)
                 WHERE provider IS NOT NULL AND source IS NOT NULL",
            )?;
            Ok(stmt
                .query_map([], |row| Ok((row.get(0)?, row.get(1)?)))?
                .collect::<Result<_, _>>()?)
        })
    }

    /// The `(provider, source, model)` of every held attempt, so fresh headroom
    /// wakes only when at least one held model/group on that source now fits.
    pub fn quota_held_targets(&self) -> Result<Vec<(String, String, Option<String>)>, StoreError> {
        store_blocking(|| {
            let conn = self.conn();
            let mut stmt = conn.prepare(
                "SELECT DISTINCT provider, source, model FROM (
                     SELECT CASE WHEN json_valid(receipt) THEN json_extract(receipt, '$.provider') END AS provider,
                            CASE WHEN json_valid(receipt) THEN json_extract(receipt, '$.source') END AS source,
                            CASE WHEN json_valid(receipt) THEN json_extract(receipt, '$.model') END AS model
                     FROM quota_attempts WHERE claimed=0)
                 WHERE provider IS NOT NULL AND source IS NOT NULL",
            )?;
            Ok(stmt
                .query_map([], |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)))?
                .collect::<Result<_, _>>()?)
        })
    }

    pub fn quota_receipt(&self, attempt_id: &str) -> Result<Option<String>, StoreError> {
        store_blocking(|| {
            self.conn()
                .query_row(
                    "SELECT receipt FROM quota_attempts WHERE attempt_id=?1",
                    [attempt_id],
                    |row| row.get(0),
                )
                .optional()
                .map_err(StoreError::from)
        })
    }

    /// Claim a provider request once. Doc commands pass their command id so
    /// the crash/replay ledger and the receipt advance in one transaction.
    pub fn claim_quota_attempt(
        &self,
        attempt: &QuotaAttemptRecord<'_>,
        command_id: Option<&str>,
    ) -> Result<bool, StoreError> {
        Ok(self.claim_quota_attempt_checked(attempt, command_id)? == QuotaWrite::Written)
    }

    /// [`Self::claim_quota_attempt`], saying why a claim was refused.
    pub fn claim_quota_attempt_checked(
        &self,
        attempt: &QuotaAttemptRecord<'_>,
        command_id: Option<&str>,
    ) -> Result<QuotaWrite, StoreError> {
        store_blocking(|| {
            let mut conn = self.conn();
            let tx = conn.transaction()?;
            let changed = tx.execute(
                "INSERT INTO quota_attempts (attempt_id, operation_id, chat_id, claimed, receipt)
                 VALUES (?1, ?2, ?3, 1, ?4)
                 ON CONFLICT(attempt_id) DO UPDATE SET claimed=1, receipt=excluded.receipt
                 WHERE quota_attempts.claimed=0
                   AND quota_attempts.operation_id=excluded.operation_id
                   AND quota_attempts.chat_id=excluded.chat_id",
                params![
                    attempt.attempt_id,
                    attempt.operation_id,
                    attempt.chat_id,
                    attempt.receipt
                ],
            )?;
            if changed == 0 {
                return Self::quota_refusal(&tx, attempt);
            }
            if let Some(command_id) = command_id {
                let marked = tx.execute(
                    "INSERT OR IGNORE INTO processed_commands (command_id, processed_at)
                     VALUES (?1, ?2)",
                    params![command_id, now_ms()],
                )?;
                if marked == 0 {
                    return Ok(QuotaWrite::AlreadyClaimed);
                }
            }
            tx.commit()?;
            Ok(QuotaWrite::Written)
        })
    }

    // Every snapshot path, including ACK/cursor persistence, must retain a
    // replay obligation for operations whose outbox write failed. Invalidate
    // the marker atomically with those operations becoming durable in a snapshot.
    fn invalidate_failed_publication(
        &self,
        tx: &rusqlite::Transaction<'_>,
        doc_id: &str,
    ) -> Result<(), StoreError> {
        if self
            .failed_publications
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .contains(doc_id)
        {
            tx.execute(
                "DELETE FROM chat_outbox_initialized WHERE doc_id=?1",
                params![doc_id],
            )?;
        }
        Ok(())
    }

    fn conn(&self) -> MutexGuard<'_, Connection> {
        // A poisoned lock only means another thread panicked mid-query; the
        // connection itself is still usable.
        self.conn.lock().unwrap_or_else(PoisonError::into_inner)
    }
}

fn migrate(conn: &mut Connection) -> Result<(), StoreError> {
    conn.execute_batch(
        "CREATE TABLE IF NOT EXISTS schema_migrations (
            version    INTEGER PRIMARY KEY,
            applied_at INTEGER NOT NULL
         ) STRICT",
    )?;
    let current: i64 = conn.query_row(
        "SELECT COALESCE(MAX(version), 0) FROM schema_migrations",
        [],
        |row| row.get(0),
    )?;
    for (index, sql) in MIGRATIONS.iter().enumerate() {
        let version = index as i64 + 1;
        if version <= current {
            continue;
        }
        let tx = conn.transaction()?;
        tx.execute_batch(sql)?;
        tx.execute(
            "INSERT INTO schema_migrations (version, applied_at) VALUES (?1, ?2)",
            params![version, now_ms()],
        )?;
        tx.commit()?;
    }
    Ok(())
}

fn now_ms() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as i64)
        .unwrap_or(0)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn quota_hold_survives_restart_and_claim_consumes_command_once() {
        let dir = tempfile::tempdir().unwrap();
        let held = QuotaAttemptRecord {
            attempt_id: "attempt-1",
            operation_id: "operation",
            chat_id: "owner",
            receipt: "held",
        };
        let store = DocsStore::open(dir.path()).unwrap();
        assert!(store.save_quota_hold(&held).unwrap());
        assert!(!store.is_processed("command").unwrap());
        drop(store);

        let store = DocsStore::open(dir.path()).unwrap();
        assert_eq!(
            store.quota_attempt_state("attempt-1").unwrap(),
            Some(QuotaAttemptState::Held)
        );
        let wrong_chat = QuotaAttemptRecord {
            chat_id: "another",
            ..held
        };
        assert!(
            !store
                .claim_quota_attempt(&wrong_chat, Some("command"))
                .unwrap()
        );
        assert!(!store.is_processed("command").unwrap());

        let accepted = QuotaAttemptRecord {
            receipt: "allowed",
            ..held
        };
        assert!(
            store
                .claim_quota_attempt(&accepted, Some("command"))
                .unwrap()
        );
        assert!(store.is_processed("command").unwrap());
        drop(store);

        let store = DocsStore::open(dir.path()).unwrap();
        assert_eq!(
            store.quota_attempt_state("attempt-1").unwrap(),
            Some(QuotaAttemptState::Claimed)
        );
        assert!(!store.save_quota_hold(&held).unwrap());
        assert!(
            !store
                .claim_quota_attempt(&accepted, Some("command"))
                .unwrap()
        );

        // A separately identified retry may execute, but cannot reuse a
        // consumed delivery command or leave a false receipt behind.
        let retry = QuotaAttemptRecord {
            attempt_id: "attempt-2",
            ..accepted
        };
        assert!(!store.claim_quota_attempt(&retry, Some("command")).unwrap());
        assert_eq!(store.quota_attempt_state("attempt-2").unwrap(), None);
        assert!(
            store
                .claim_quota_attempt(&retry, Some("retry-command"))
                .unwrap()
        );
    }

    #[test]
    fn a_refused_quota_write_says_whether_it_was_a_replay_or_a_mismatch() {
        let dir = tempfile::tempdir().unwrap();
        let store = DocsStore::open(dir.path()).unwrap();
        let held = QuotaAttemptRecord {
            attempt_id: "attempt-1",
            operation_id: "operation",
            chat_id: "owner",
            receipt: "held",
        };
        assert_eq!(
            store.save_quota_hold_checked(&held).unwrap(),
            QuotaWrite::Written
        );
        let other_chat = QuotaAttemptRecord {
            chat_id: "another",
            ..held
        };
        let other_operation = QuotaAttemptRecord {
            operation_id: "another",
            ..held
        };
        for refused in [&other_chat, &other_operation] {
            assert_eq!(
                store.save_quota_hold_checked(refused).unwrap(),
                QuotaWrite::Mismatch
            );
            assert_eq!(
                store.claim_quota_attempt_checked(refused, None).unwrap(),
                QuotaWrite::Mismatch
            );
        }
        assert_eq!(
            store
                .claim_quota_attempt_checked(&held, Some("command"))
                .unwrap(),
            QuotaWrite::Written
        );
        // The same identity after a claim is a replay, not a mismatch.
        assert_eq!(
            store.save_quota_hold_checked(&held).unwrap(),
            QuotaWrite::AlreadyClaimed
        );
        assert_eq!(
            store
                .claim_quota_attempt_checked(&held, Some("command"))
                .unwrap(),
            QuotaWrite::AlreadyClaimed
        );
        // A mismatch against a claimed attempt is still a mismatch.
        assert_eq!(
            store.save_quota_hold_checked(&other_chat).unwrap(),
            QuotaWrite::Mismatch
        );
    }

    #[test]
    fn discarding_held_attempts_never_touches_a_claimed_one() {
        let dir = tempfile::tempdir().unwrap();
        let store = DocsStore::open(dir.path()).unwrap();
        let record = |attempt_id, chat_id| QuotaAttemptRecord {
            attempt_id,
            operation_id: "operation",
            chat_id,
            receipt: "held",
        };
        for (attempt, chat) in [("a", "one"), ("b", "one"), ("c", "two"), ("claimed", "one")] {
            assert!(store.save_quota_hold(&record(attempt, chat)).unwrap());
        }
        assert!(
            store
                .claim_quota_attempt(&record("claimed", "one"), None)
                .unwrap()
        );
        assert!(store.has_held_quota_attempts().unwrap());

        assert!(store.discard_quota_hold("a").unwrap());
        assert!(!store.discard_quota_hold("a").unwrap());
        assert!(!store.discard_quota_hold("claimed").unwrap());
        assert_eq!(store.discard_quota_holds_for_chat("one").unwrap(), 1);
        assert_eq!(
            store.quota_attempt_state("claimed").unwrap(),
            Some(QuotaAttemptState::Claimed)
        );
        assert_eq!(
            store.quota_held_chats(None).unwrap(),
            vec!["two".to_owned()]
        );
        assert_eq!(store.discard_quota_holds_for_chat("two").unwrap(), 1);
        assert!(!store.has_held_quota_attempts().unwrap());
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn contended_connection_does_not_starve_a_two_worker_runtime() {
        use std::sync::Arc;
        let dir = tempfile::tempdir().unwrap();
        let store = Arc::new(DocsStore::open(dir.path()).unwrap());
        let holder = store.clone();
        let (locked_tx, locked_rx) = std::sync::mpsc::channel();
        let holding = std::thread::spawn(move || {
            let _connection = holder.conn();
            locked_tx.send(()).unwrap();
            std::thread::sleep(std::time::Duration::from_millis(600));
        });
        locked_rx.recv().unwrap();
        let started = std::time::Instant::now();
        let write = store.clone();
        let a = tokio::spawn(async move {
            write.save_snapshot("whale", &[0; 1024]).unwrap();
        });
        let read = store.clone();
        let b = tokio::spawn(async move {
            read.load_snapshot("registry1").unwrap();
        });
        // Both contenders have a chance to enter the shared connection wait.
        tokio::time::sleep(std::time::Duration::from_millis(30)).await;
        assert!(
            started.elapsed() < std::time::Duration::from_millis(300),
            "SQLite contenders monopolized both runtime workers"
        );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let socket = tokio::net::TcpStream::connect(listener.local_addr().unwrap())
            .await
            .unwrap();
        let _accepted = listener.accept().await.unwrap();
        assert!(
            started.elapsed() < std::time::Duration::from_millis(300),
            "network progress waited for SQLite"
        );
        drop(socket);
        a.await.unwrap();
        b.await.unwrap();
        holding.join().unwrap();
    }

    #[test]
    fn concurrent_ledger_claims_select_one_transition_and_recover_the_winner() {
        let dir = tempfile::tempdir().unwrap();
        let store = DocsStore::open(dir.path()).unwrap();
        let prefix = "worker-swap-request:example:";
        let barrier = std::sync::Barrier::new(2);
        let (started, cancelled) = std::thread::scope(|scope| {
            let claim = |state: &'static str| {
                let store = &store;
                let barrier = &barrier;
                scope.spawn(move || {
                    barrier.wait();
                    store.claim_processed_prefix(prefix, state).unwrap()
                })
            };
            let started = claim("started");
            let cancelled = claim("cancelled");
            (started.join().unwrap(), cancelled.join().unwrap())
        });
        assert_ne!(started, cancelled);
        let state = if started { "started" } else { "cancelled" };
        let key = format!("{prefix}{state}");
        drop(store);
        let store = DocsStore::open(dir.path()).unwrap();
        assert_eq!(store.unfinished_commands_with_prefix(prefix).unwrap(), vec![key.clone()]);
        assert!(!store.claim_processed_prefix(prefix, "other").unwrap());
        assert!(store.mark_processed(&format!("terminal:{key}")).unwrap());
        assert!(store.unfinished_commands_with_prefix(prefix).unwrap().is_empty());
        assert_eq!(store.processed_command_with_prefix(prefix).unwrap(), Some(key));
    }

    #[test]
    fn verified_cursor_marker_tracks_atomic_snapshot_writes() {
        let dir = tempfile::tempdir().unwrap();
        let store = DocsStore::open(dir.path()).unwrap();
        store
            .save_snapshot_with_cursor("chat", b"old", 69000, 2)
            .unwrap();
        assert!(!store.snapshot_cursor_verified("chat").unwrap());
        store
            .save_verified_snapshot_with_cursor("chat", b"safe", 69001, 2)
            .unwrap();
        assert!(store.snapshot_cursor_verified("chat").unwrap());
        drop(store);
        let store = DocsStore::open(dir.path()).unwrap();
        assert!(store.snapshot_cursor_verified("chat").unwrap());
        assert_eq!(
            store.load_snapshot_with_cursor("chat").unwrap(),
            Some((b"safe".to_vec(), 69001, 2))
        );
        store
            .save_snapshot_with_cursor("chat", b"replacement", 0, 2)
            .unwrap();
        assert!(
            !store.snapshot_cursor_verified("chat").unwrap(),
            "unverified replacement invalidates trust"
        );
    }

    #[test]
    fn snapshot_roundtrip_and_overwrite() {
        let dir = tempfile::tempdir().unwrap();
        let store = DocsStore::open(dir.path()).unwrap();

        assert_eq!(store.load_snapshot("chat-1").unwrap(), None);
        store.save_snapshot("chat-1", b"v1").unwrap();
        assert_eq!(
            store.load_snapshot("chat-1").unwrap().as_deref(),
            Some(&b"v1"[..])
        );
        store.save_snapshot("chat-1", b"v2-longer-bytes").unwrap();
        assert_eq!(
            store.load_snapshot("chat-1").unwrap().as_deref(),
            Some(&b"v2-longer-bytes"[..])
        );
        // Distinct docs do not collide.
        store.save_snapshot("chat-2", b"other").unwrap();
        assert_eq!(
            store.load_snapshot("chat-1").unwrap().as_deref(),
            Some(&b"v2-longer-bytes"[..])
        );
    }

    #[test]
    fn cursor_rides_the_snapshot_row() {
        let dir = tempfile::tempdir().unwrap();
        let store = DocsStore::open(dir.path()).unwrap();

        // Plain saves (pre-chat2 path) read back with cursor/epoch 0.
        store.save_snapshot("chat-1", b"v1").unwrap();
        assert_eq!(
            store.load_snapshot_with_cursor("chat-1").unwrap(),
            Some((b"v1".to_vec(), 0, 0))
        );
        // Cursor and bytes land together; a re-save moves both.
        store
            .save_snapshot_with_cursor("chat-1", b"v2", 41, 2)
            .unwrap();
        assert_eq!(
            store.load_snapshot_with_cursor("chat-1").unwrap(),
            Some((b"v2".to_vec(), 41, 2))
        );
        // Plain load still works for cursor-written rows.
        assert_eq!(
            store.load_snapshot("chat-1").unwrap().as_deref(),
            Some(&b"v2"[..])
        );
        // A plain save (legacy caller) clears nothing — cursor persists…
        store.save_snapshot("chat-1", b"v3").unwrap();
        let (bytes, cursor, epoch) = store.load_snapshot_with_cursor("chat-1").unwrap().unwrap();
        assert_eq!((bytes.as_slice(), cursor, epoch), (&b"v3"[..], 41, 2));
    }

    #[test]
    fn processed_ledger_claims_exactly_once() {
        let dir = tempfile::tempdir().unwrap();
        let store = DocsStore::open(dir.path()).unwrap();

        assert!(!store.is_processed("cmd-1").unwrap());
        assert!(store.mark_processed("cmd-1").unwrap(), "first mark claims");
        assert!(store.is_processed("cmd-1").unwrap());
        assert!(
            !store.mark_processed("cmd-1").unwrap(),
            "second mark must not re-claim"
        );
    }

    #[test]
    fn snapshot_and_processed_marks_commit_together() {
        let dir = tempfile::tempdir().unwrap();
        let store = DocsStore::open(dir.path()).unwrap();
        store.mark_processed("already").unwrap();
        store
            .save_snapshot_marking_processed(
                "registry1",
                b"bytes",
                &["op-a".to_owned(), "already".to_owned()],
            )
            .unwrap();
        assert_eq!(
            store.load_snapshot("registry1").unwrap().as_deref(),
            Some(&b"bytes"[..])
        );
        assert!(store.is_processed("op-a").unwrap());
        assert!(store.is_processed("already").unwrap());
    }

    #[test]
    fn reopen_preserves_data_and_migrations_are_idempotent() {
        let dir = tempfile::tempdir().unwrap();
        {
            let store = DocsStore::open(dir.path()).unwrap();
            store.save_snapshot("chat-1", b"persisted").unwrap();
            store.mark_processed("cmd-1").unwrap();
        }
        let store = DocsStore::open(dir.path()).unwrap(); // re-runs migrate()
        assert_eq!(
            store.load_snapshot("chat-1").unwrap().as_deref(),
            Some(&b"persisted"[..])
        );
        assert!(store.is_processed("cmd-1").unwrap());
        assert!(!store.mark_processed("cmd-1").unwrap());
    }
}

#[cfg(test)]
mod publication_tests {
    use super::*;
    #[test]
    fn outbox_survives_restart_initializes_once_and_preserves_cursor() {
        let dir = tempfile::tempdir().unwrap();
        let original;
        {
            let store = DocsStore::open(dir.path()).unwrap();
            store
                .save_snapshot_with_cursor("chat", b"snapshot", 40229, 2)
                .unwrap();
            store
                .initialize_chat_outbox("chat", &[b"legacy-tail".to_vec()])
                .unwrap();
            original = store.pending_chat_updates("chat").unwrap();
            store
                .enqueue_chat_update("chat", "stable-id", b"new-turn")
                .unwrap();
            store
                .enqueue_chat_update("chat", "stable-id", b"new-turn")
                .unwrap();
        }
        let store = DocsStore::open(dir.path()).unwrap();
        store
            .initialize_chat_outbox("chat", &[b"must-not-reseed".to_vec()])
            .unwrap();
        let pending = store.pending_chat_updates("chat").unwrap();
        assert_eq!(pending.len(), 2);
        assert_eq!(pending[0], original[0]);
        assert_eq!(pending[1], ("stable-id".into(), b"new-turn".to_vec()));
        assert_eq!(
            store.load_snapshot_with_cursor("chat").unwrap().unwrap(),
            (b"snapshot".to_vec(), 40229, 2)
        );
        store
            .acknowledge_chat_update("other-chat", "stable-id")
            .unwrap();
        assert_eq!(store.pending_chat_updates("chat").unwrap().len(), 2);
        store.acknowledge_chat_update("chat", "stable-id").unwrap();
        assert_eq!(store.pending_chat_updates("chat").unwrap(), original);
        store.delete_snapshot("chat").unwrap();
        assert!(store.pending_chat_updates("chat").unwrap().is_empty());
        assert!(!store.chat_outbox_initialized("chat").unwrap());
    }
}

#[cfg(test)]
mod publication_failure_tests {
    use super::*;
    #[test]
    fn cursor_save_after_failed_outbox_write_keeps_a_durable_replay_obligation() {
        for cursor_save in [false, true] {
            let dir = tempfile::tempdir().unwrap();
            let store = DocsStore::open(dir.path()).unwrap();
            store
                .save_snapshot_with_cursor("chat", b"before", 42, 2)
                .unwrap();
            store.initialize_chat_outbox("chat", &[]).unwrap();
            store.conn().execute_batch("CREATE TRIGGER fail_publication BEFORE INSERT ON chat_outbox BEGIN SELECT RAISE(FAIL, 'injected disk failure'); END;").unwrap();
            assert!(
                store
                    .enqueue_chat_update("chat", "batch", b"cleanup")
                    .is_err()
            );
            if cursor_save {
                store
                    .save_snapshot_with_cursor("chat", b"after", 43, 2)
                    .unwrap();
            } else {
                store.save_snapshot("chat", b"after").unwrap();
            }
            drop(store);
            let reopened = DocsStore::open(dir.path()).unwrap();
            assert!(!reopened.chat_outbox_initialized("chat").unwrap());
            assert_eq!(
                reopened.load_snapshot_with_cursor("chat").unwrap().unwrap(),
                (b"after".to_vec(), if cursor_save { 43 } else { 42 }, 2)
            );
        }
    }
}
