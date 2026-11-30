//! SQL of the approved-build tables (`docs/internal/approved-build-recovery-matrix.md`). Every
//! operation here is one transaction; the policy around them lives in [`super::super::approved`].

use super::{Store, get_job, mark_pending, store_error};
use crate::build_jobs::approved::{
    ApprovedBuild, ApprovedState, Binding, CancelOutcome, Decision, FrozenSpec, FrozenSuite, Intake,
    IntakeKind, REFUSAL_KEEP_PER_CALLER, REFUSAL_KEEP_TOTAL,
};
use crate::build_jobs::{BuildJobError, Job, JobState};
use rusqlite::{Connection, OptionalExtension, Row, params};

const APPROVED_COLUMNS: &str = "id, item, space_id, sha, suite_id, argv_hash, generation, spec_json, repo_dir, \
    decided_by, rule_id, needs_card, owner_chat, wake_target, job_id, state, reason, order_started_at, order_op, \
    flagged, cancelled_by_withdraw, created_at, updated_at, branch";

fn qualified_approved_columns() -> String {
    APPROVED_COLUMNS
        .split(',')
        .map(|c| format!("a.{}", c.trim()))
        .collect::<Vec<_>>()
        .join(", ")
}

fn row_approved(row: &Row<'_>) -> rusqlite::Result<ApprovedBuild> {
    let spec: Option<String> = row.get(7)?;
    let state: String = row.get(15)?;
    Ok(ApprovedBuild {
        id: row.get(0)?,
        item: row.get(1)?,
        space_id: row.get(2)?,
        sha: row.get(3)?,
        suite_id: row.get(4)?,
        argv_hash: row.get(5)?,
        generation: row.get(6)?,
        spec: spec.and_then(|text| serde_json::from_str::<FrozenSpec>(&text).ok()),
        repo_dir: row.get(8)?,
        decided_by: row.get(9)?,
        rule_id: row.get(10)?,
        needs_card: row.get::<_, i64>(11)? != 0,
        owner_chat: row.get(12)?,
        wake_target: row.get(13)?,
        job_id: row.get(14)?,
        state: ApprovedState::parse(&state).unwrap_or(ApprovedState::Blocked),
        reason: row.get(16)?,
        order_started_at: row.get(17)?,
        order_op: row.get(18)?,
        flagged: row.get(19)?,
        cancelled_by_withdraw: row.get::<_, i64>(20)? != 0,
        created_at: row.get(21)?,
        updated_at: row.get(22)?,
        branch: row.get(23)?,
    })
}

fn get_row(c: &Connection, id: &str) -> rusqlite::Result<Option<ApprovedBuild>> {
    c.query_row(
        &format!("SELECT {APPROVED_COLUMNS} FROM approved_builds WHERE id=?1"),
        [id],
        row_approved,
    )
    .optional()
}

fn latest_for_k(
    c: &Connection,
    item: &str,
    sha: &str,
    suite_id: &str,
    argv_hash: &str,
) -> rusqlite::Result<Option<ApprovedBuild>> {
    c.query_row(
        &format!(
            "SELECT {APPROVED_COLUMNS} FROM approved_builds WHERE item=?1 AND sha=?2 AND suite_id=?3 AND argv_hash=?4 \
             ORDER BY generation DESC LIMIT 1"
        ),
        params![item, sha, suite_id, argv_hash],
        row_approved,
    )
    .optional()
}

/// Give every stored suite and approval the hash its own command, host and timeout now have.
/// A database made by an earlier, unreleased commit hashed more of the spec (its directory and
/// branch as well), and comparing such a hash with a new one would block a pending approval for a
/// change nobody made. This runs on every open and changes nothing once the hashes agree. A row
/// whose new hash would collide with another row of the same commit, suite and generation is left
/// as it was.
pub(super) fn rehash_suites(c: &Connection) -> rusqlite::Result<usize> {
    let mut changed = 0;
    let suites: Vec<(String, String, String)> = {
        let mut stmt = c.prepare("SELECT item, spec_json, argv_hash FROM frozen_suites")?;
        stmt.query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))?.collect::<rusqlite::Result<_>>()?
    };
    for (item, spec_json, stored) in suites {
        let Ok(spec) = serde_json::from_str::<FrozenSpec>(&spec_json) else { continue };
        let fresh = spec.hash();
        if fresh != stored {
            changed += c.execute("UPDATE frozen_suites SET argv_hash=?2 WHERE item=?1", params![item, fresh])?;
        }
    }
    let rows: Vec<(String, String, String)> = {
        let mut stmt = c.prepare("SELECT id, spec_json, argv_hash FROM approved_builds WHERE spec_json IS NOT NULL")?;
        stmt.query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))?.collect::<rusqlite::Result<_>>()?
    };
    for (id, spec_json, stored) in rows {
        let Ok(spec) = serde_json::from_str::<FrozenSpec>(&spec_json) else { continue };
        let fresh = spec.hash();
        if fresh != stored {
            changed += c.execute("UPDATE OR IGNORE approved_builds SET argv_hash=?2 WHERE id=?1", params![id, fresh])?;
        }
    }
    Ok(changed)
}

/// The owner a job linked to `row_id` is created for, when the row is still waiting for its job.
pub(super) fn link_target(c: &Connection, row_id: &str) -> Result<String, BuildJobError> {
    let row: Option<(String, String, Option<String>, String, String, String)> = c
        .query_row(
            "SELECT owner_chat, state, job_id, item, suite_id, argv_hash FROM approved_builds WHERE id=?1",
            [row_id],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?, r.get(5)?)),
        )
        .optional()
        .map_err(store_error)?;
    let Some((owner, state, None, item, suite_id, argv_hash)) = row else {
        return Err(BuildJobError::NotFound(row_id.to_owned()));
    };
    // The suite is read in this transaction: one frozen after the sweep validated the row (R13)
    // must not get a job for the old command.
    let frozen = frozen_suite_tx(c, &item).map_err(store_error)?;
    let same = frozen.is_some_and(|s| s.suite_id == suite_id && s.argv_hash == argv_hash);
    if state == "pending" && same { Ok(owner) } else { Err(BuildJobError::NotFound(row_id.to_owned())) }
}

/// Link `job_id` to the row that is still waiting for one, whatever state the job is in.
pub(super) fn link_job(c: &Connection, row_id: &str, job_id: &str, now: i64) -> Result<(), BuildJobError> {
    let changed = c
        .execute(
            "UPDATE approved_builds SET job_id=?2, state='enqueued', reason=NULL, updated_at=?3 \
             WHERE id=?1 AND job_id IS NULL AND state IN ('pending','blocked')",
            params![row_id, job_id, now],
        )
        .map_err(store_error)?;
    if changed == 1 { Ok(()) } else { Err(BuildJobError::NotFound(row_id.to_owned())) }
}

fn set_state(
    c: &Connection,
    id: &str,
    state: ApprovedState,
    reason: Option<&str>,
    now: i64,
) -> rusqlite::Result<()> {
    c.execute(
        "UPDATE approved_builds SET state=?2, reason=?3, updated_at=?4 WHERE id=?1",
        params![id, state.as_str(), reason, now],
    )?;
    Ok(())
}

fn add_approver(c: &Connection, row_id: &str, b: &Binding) -> rusqlite::Result<()> {
    c.execute(
        "INSERT OR IGNORE INTO approved_build_approvers(row_id, dispatch_op_id, reviewer_chat, dispatch_started_at) \
         VALUES(?1,?2,?3,?4)",
        params![row_id, b.dispatch_op_id, b.reviewer_chat, b.dispatch_started_at],
    )?;
    Ok(())
}

fn set_verdict(c: &Connection, dispatch_op_id: &str, outcome: &str, row_id: Option<&str>, now: i64) -> rusqlite::Result<()> {
    c.execute(
        "INSERT INTO dispatch_verdicts(dispatch_op_id, outcome, row_id, at) VALUES(?1,?2,?3,?4) \
         ON CONFLICT(dispatch_op_id) DO UPDATE SET outcome=excluded.outcome, \
           row_id=COALESCE(excluded.row_id, dispatch_verdicts.row_id), at=excluded.at",
        params![dispatch_op_id, outcome, row_id, now],
    )?;
    Ok(())
}

/// A refused call: audited, never given a K slot, never changing a row.
fn refuse(
    c: &Connection,
    caller: &str,
    reason: &str,
    detail: &str,
    job_id: Option<String>,
    now: i64,
) -> rusqlite::Result<Intake> {
    audit(c, caller, reason, detail, now)?;
    let mut out = Intake::of(IntakeKind::Refused);
    out.reason = Some(reason.to_owned());
    out.job_id = job_id;
    Ok(out)
}

fn audit(c: &Connection, caller: &str, reason: &str, detail: &str, now: i64) -> rusqlite::Result<()> {
    c.execute(
        "INSERT INTO approval_refusals(caller_chat, at, reason, detail) VALUES(?1,?2,?3,?4)",
        params![caller, now, reason, detail],
    )?;
    c.execute(
        "DELETE FROM approval_refusals WHERE caller_chat=?1 AND id NOT IN \
           (SELECT id FROM approval_refusals WHERE caller_chat=?1 ORDER BY id DESC LIMIT ?2)",
        params![caller, REFUSAL_KEEP_PER_CALLER],
    )?;
    c.execute(
        "DELETE FROM approval_refusals WHERE id NOT IN (SELECT id FROM approval_refusals ORDER BY id DESC LIMIT ?1)",
        params![REFUSAL_KEEP_TOTAL],
    )?;
    Ok(())
}

/// Leave a job's waiter (or cancel it) in one transaction. A chat that is the job's sole waiter
/// cancels a job that has not started; a running job is never touched; another waiter keeps it.
fn cancel_if_sole_waiter_tx(c: &Connection, job_id: &str, chat_id: &str, now: i64) -> rusqlite::Result<CancelOutcome> {
    let state: Option<String> = c
        .query_row("SELECT state FROM jobs WHERE id=?1", [job_id], |r| r.get(0))
        .optional()?;
    let Some(state) = state.as_deref().and_then(JobState::parse) else {
        return Ok(CancelOutcome::Finished);
    };
    if state.is_terminal() {
        return Ok(CancelOutcome::Finished);
    }
    if state == JobState::Running {
        return Ok(CancelOutcome::Running);
    }
    let waiters: i64 = c.query_row("SELECT COUNT(*) FROM waiters WHERE job_id=?1", [job_id], |r| r.get(0))?;
    let mine: i64 = c.query_row(
        "SELECT COUNT(*) FROM waiters WHERE job_id=?1 AND chat_id=?2",
        params![job_id, chat_id],
        |r| r.get(0),
    )?;
    if waiters > mine {
        c.execute("DELETE FROM waiters WHERE job_id=?1 AND chat_id=?2", params![job_id, chat_id])?;
        return Ok(CancelOutcome::Detached);
    }
    let changed = c.execute(
        "UPDATE jobs SET state='cancelled', reason='withdrawn', finished_at=?2 \
         WHERE id=?1 AND state IN ('awaiting_approval','queued')",
        params![job_id, now],
    )?;
    if changed == 0 {
        return Ok(CancelOutcome::Running);
    }
    mark_pending(c, job_id)?;
    Ok(CancelOutcome::Cancelled)
}

/// Order a new or revived row against the others of its item and suite. A later-ordered row,
/// whatever its state, supersedes this one; otherwise this row supersedes every earlier one.
fn apply_order(c: &Connection, row: &ApprovedBuild, now: i64) -> rusqlite::Result<Vec<Job>> {
    if row.suite_id.is_empty() {
        return Ok(Vec::new());
    }
    let later: Option<String> = c
        .query_row(
            "SELECT sha FROM approved_builds WHERE item=?1 AND suite_id=?2 AND sha<>?3 \
               AND (order_started_at, order_op) > (?4, ?5) LIMIT 1",
            params![row.item, row.suite_id, row.sha, row.order_started_at, row.order_op],
            |r| r.get(0),
        )
        .optional()?;
    if let Some(sha) = later {
        set_state(c, &row.id, ApprovedState::Superseded, Some(&format!("superseded by {sha}")), now)?;
        return Ok(Vec::new());
    }
    let earlier: Vec<ApprovedBuild> = {
        let mut stmt = c.prepare(&format!(
            "SELECT {APPROVED_COLUMNS} FROM approved_builds WHERE item=?1 AND suite_id=?2 AND sha<>?3 \
               AND state IN ('pending','blocked','enqueued') AND (order_started_at, order_op) < (?4, ?5)"
        ))?;
        stmt.query_map(
            params![row.item, row.suite_id, row.sha, row.order_started_at, row.order_op],
            row_approved,
        )?
        .collect::<rusqlite::Result<_>>()?
    };
    let mut cancelled = Vec::new();
    for old in earlier {
        // A build that already ran stays as it is: a later approval of it reads "already ran".
        if let Some(job) = old.job_id.as_deref().map(|id| get_job(c, id)).transpose()?.flatten()
            && job.state.is_terminal()
        {
            continue;
        }
        set_state(c, &old.id, ApprovedState::Superseded, Some(&format!("superseded by {}", row.sha)), now)?;
        let Some(job_id) = old.job_id.as_deref() else { continue };
        match cancel_if_sole_waiter_tx(c, job_id, &old.owner_chat, now)? {
            CancelOutcome::Cancelled => {
                c.execute(
                    "UPDATE approved_builds SET cancelled_by_withdraw=1 WHERE id=?1",
                    [&old.id],
                )?;
                if let Some(job) = get_job(c, job_id)? {
                    cancelled.push(job);
                }
            }
            CancelOutcome::Running => {
                c.execute("UPDATE approved_builds SET flagged='superseded while running' WHERE id=?1", [&old.id])?;
            }
            CancelOutcome::Detached | CancelOutcome::Finished => {}
        }
    }
    Ok(cancelled)
}

fn insert_row(
    c: &Connection,
    b: &Binding,
    suite: Option<&FrozenSuite>,
    decision: Option<&Decision>,
    generation: i64,
    now: i64,
) -> rusqlite::Result<ApprovedBuild> {
    let id = crate::new_id();
    let (suite_id, argv_hash, spec, decided_by, rule_id, needs_card, state, reason) = match (suite, decision) {
        (Some(suite), Some(decision)) => (
            suite.suite_id.clone(),
            suite.argv_hash.clone(),
            serde_json::to_string(&suite.spec).ok(),
            Some(decision.decided_by.clone()),
            decision.rule_id.clone(),
            decision.rule_id.is_none(),
            ApprovedState::Pending,
            None,
        ),
        _ => (
            String::new(),
            String::new(),
            None,
            None,
            None,
            false,
            ApprovedState::Blocked,
            Some("no frozen suite".to_owned()),
        ),
    };
    c.execute(
        "INSERT INTO approved_builds(id, item, space_id, sha, suite_id, argv_hash, generation, spec_json, repo_dir, \
           decided_by, rule_id, needs_card, owner_chat, wake_target, state, reason, order_started_at, order_op, \
           created_at, updated_at, branch) VALUES(?1,?2,?3,?4,?5,?6,?7,?8,?9,?10,?11,?12,?13,?13,?14,?15,?16,?17,?18,?18,?19)",
        params![
            id,
            b.item,
            b.space_id,
            b.sha,
            suite_id,
            argv_hash,
            generation,
            spec,
            b.repo_dir,
            decided_by,
            rule_id,
            needs_card as i64,
            b.owner_chat,
            state.as_str(),
            reason,
            b.dispatch_started_at,
            b.dispatch_op_id,
            now,
            b.branch
        ],
    )?;
    Ok(get_row(c, &id)?.expect("row just inserted"))
}

impl Store {
    pub fn frozen_suite(&self, item: &str) -> Result<Option<FrozenSuite>, BuildJobError> {
        self.with(|c| frozen_suite_tx(c, item))
    }

    /// Replace the item's current suite. Rows still waiting under another suite id or hash are
    /// blocked; a job that exists is never touched.
    pub fn freeze_suite(&self, suite: &FrozenSuite, now: i64) -> Result<(), BuildJobError> {
        let spec = serde_json::to_string(&suite.spec).map_err(store_error)?;
        self.with(|c| {
            let tx = c.transaction()?;
            tx.execute(
                "INSERT INTO frozen_suites(item, space_id, suite_id, argv_hash, spec_json, frozen_by, frozen_at) \
                 VALUES(?1,?2,?3,?4,?5,?6,?7) ON CONFLICT(item) DO UPDATE SET space_id=excluded.space_id, \
                   suite_id=excluded.suite_id, argv_hash=excluded.argv_hash, spec_json=excluded.spec_json, \
                   frozen_by=excluded.frozen_by, frozen_at=excluded.frozen_at",
                params![suite.item, suite.space_id, suite.suite_id, suite.argv_hash, spec, suite.frozen_by, now],
            )?;
            tx.execute(
                "UPDATE approved_builds SET state='blocked', reason='the frozen suite changed since this approval', updated_at=?4 \
                 WHERE item=?1 AND state='pending' AND suite_id<>'' AND (suite_id<>?2 OR argv_hash<>?3)",
                params![suite.item, suite.suite_id, suite.argv_hash, now],
            )?;
            tx.commit()
        })
    }

    pub fn approved_build(&self, id: &str) -> Result<Option<ApprovedBuild>, BuildJobError> {
        self.with(|c| get_row(c, id))
    }

    pub fn approved_builds_for_item(&self, item: &str) -> Result<Vec<ApprovedBuild>, BuildJobError> {
        self.with(|c| {
            let mut stmt = c.prepare(&format!(
                "SELECT {APPROVED_COLUMNS} FROM approved_builds WHERE item=?1 ORDER BY created_at, generation"
            ))?;
            stmt.query_map([item], row_approved)?.collect()
        })
    }

    pub fn approvers_of(&self, row_id: &str) -> Result<Vec<String>, BuildJobError> {
        self.with(|c| {
            let mut stmt = c.prepare(
                "SELECT dispatch_op_id FROM approved_build_approvers WHERE row_id=?1 ORDER BY dispatch_started_at, dispatch_op_id",
            )?;
            stmt.query_map([row_id], |r| r.get(0))?.collect()
        })
    }

    pub fn refusals_of(&self, caller: &str) -> Result<Vec<(String, String)>, BuildJobError> {
        self.with(|c| {
            let mut stmt = c.prepare(
                "SELECT reason, detail FROM approval_refusals WHERE caller_chat=?1 ORDER BY id DESC",
            )?;
            stmt.query_map([caller], |r| Ok((r.get(0)?, r.get(1)?)))?.collect()
        })
    }

    pub fn record_refusal(&self, caller: &str, reason: &str, detail: &str, now: i64) -> Result<(), BuildJobError> {
        self.with(|c| audit(c, caller, reason, detail, now))
    }

    /// Record an approving verdict bound to its dispatch (matrix V1 to V3, R1, R7, P7).
    pub fn approve_verdict(
        &self,
        b: &Binding,
        suite: Option<&FrozenSuite>,
        decision: Option<&Decision>,
        now: i64,
    ) -> Result<Intake, BuildJobError> {
        self.with(|c| {
            let tx = c.transaction()?;
            let out = approve_tx(&tx, b, suite, decision, now)?;
            tx.commit()?;
            Ok(out)
        })
    }

    /// Record a rejecting verdict: final for its dispatch (V3, R8).
    pub fn reject_verdict(&self, b: &Binding, now: i64) -> Result<Intake, BuildJobError> {
        self.with(|c| {
            let tx = c.transaction()?;
            let out = reject_tx(&tx, b, now)?;
            tx.commit()?;
            Ok(out)
        })
    }

    pub fn cancel_if_sole_waiter(&self, job_id: &str, chat_id: &str, now: i64) -> Result<CancelOutcome, BuildJobError> {
        self.with(|c| {
            let tx = c.transaction()?;
            let out = cancel_if_sole_waiter_tx(&tx, job_id, chat_id, now)?;
            tx.commit()?;
            Ok(out)
        })
    }

    /// The rows the sweep looks at: waiting rows, rows whose job still needs an owner or a card,
    /// and rows whose job was cancelled since `cancelled_since` (a card may still be open).
    pub fn sweep_rows(&self, cancelled_since: i64) -> Result<Vec<ApprovedBuild>, BuildJobError> {
        self.with(|c| {
            let mut stmt = c.prepare(&format!(
                "SELECT {} FROM approved_builds a LEFT JOIN jobs j ON j.id=a.job_id \
                 WHERE a.state IN ('pending','blocked') \
                    OR (a.state='enqueued' AND (j.state IN ('awaiting_approval','queued','running') \
                        OR EXISTS (SELECT 1 FROM waiters w WHERE w.job_id=a.job_id AND w.wake_state='pending'))) \
                    OR (a.job_id IS NOT NULL AND j.state='cancelled' AND j.finished_at>?1) \
                 ORDER BY a.created_at",
                qualified_approved_columns()
            ))?;
            stmt.query_map([cancelled_since], row_approved)?.collect()
        })
    }

    /// Block a waiting row with a reason; a row that moved on is left alone.
    pub fn set_blocked(&self, id: &str, reason: &str, now: i64) -> Result<(), BuildJobError> {
        self.with(|c| {
            c.execute(
                "UPDATE approved_builds SET state='blocked', reason=?2, updated_at=?3 \
                 WHERE id=?1 AND state IN ('pending','blocked') AND (state<>'blocked' OR IFNULL(reason,'')<>?2)",
                params![id, reason, now],
            )
            .map(|_| ())
        })
    }

    /// A blocked row whose blocker is gone goes back to `pending`.
    pub fn set_pending(&self, id: &str, now: i64) -> Result<(), BuildJobError> {
        self.with(|c| {
            c.execute(
                "UPDATE approved_builds SET state='pending', reason=NULL, updated_at=?2 \
                 WHERE id=?1 AND state='blocked' AND spec_json IS NOT NULL",
                params![id, now],
            )
            .map(|_| ())
        })
    }

    /// Give a row bound to no suite the item's frozen one, with its rule-or-card decision. The
    /// frozen suite must still be the one the caller matched (`NotFound` otherwise).
    pub fn bind_no_suite(
        &self,
        row_id: &str,
        suite: &FrozenSuite,
        decision: &Decision,
        now: i64,
    ) -> Result<Vec<Job>, BuildJobError> {
        let spec = serde_json::to_string(&suite.spec).map_err(store_error)?;
        self.with(|c| {
            let tx = c.transaction()?;
            let current = frozen_suite_tx(&tx, &suite.item)?;
            if current.as_ref().map(|s| (&s.suite_id, &s.argv_hash)) != Some((&suite.suite_id, &suite.argv_hash)) {
                return Err(rusqlite::Error::QueryReturnedNoRows);
            }
            let Some(row) = get_row(&tx, row_id)? else { return Err(rusqlite::Error::QueryReturnedNoRows) };
            if row.state != ApprovedState::Blocked || !row.suite_id.is_empty() {
                return Err(rusqlite::Error::QueryReturnedNoRows);
            }
            let twin = latest_for_k(&tx, &row.item, &row.sha, &suite.suite_id, &suite.argv_hash)?;
            if let Some(twin) = twin {
                match twin.state {
                    ApprovedState::Pending | ApprovedState::Blocked | ApprovedState::Enqueued => {
                        tx.execute(
                            "UPDATE OR IGNORE approved_build_approvers SET row_id=?2 WHERE row_id=?1",
                            params![row.id, twin.id],
                        )?;
                    }
                    _ => {
                        set_state(
                            &tx,
                            &row.id,
                            ApprovedState::Withdrawn,
                            Some("the same commit and suite already has a closed request; approve it again"),
                            now,
                        )?;
                        tx.commit()?;
                        return Ok(Vec::new());
                    }
                }
                tx.execute("DELETE FROM approved_build_approvers WHERE row_id=?1", [&row.id])?;
                tx.execute("UPDATE dispatch_verdicts SET row_id=?2 WHERE row_id=?1", params![row.id, twin.id])?;
                tx.execute("DELETE FROM approved_builds WHERE id=?1", [&row.id])?;
                tx.commit()?;
                return Ok(Vec::new());
            }
            tx.execute(
                "UPDATE approved_builds SET suite_id=?2, argv_hash=?3, spec_json=?4, decided_by=?5, rule_id=?6, \
                   needs_card=?7, state='pending', reason=NULL, updated_at=?8 WHERE id=?1",
                params![
                    row.id,
                    suite.suite_id,
                    suite.argv_hash,
                    spec,
                    decision.decided_by,
                    decision.rule_id,
                    decision.rule_id.is_none() as i64,
                    now
                ],
            )?;
            let bound = get_row(&tx, &row.id)?.expect("row just updated");
            let cancelled = apply_order(&tx, &bound, now)?;
            tx.commit()?;
            Ok(cancelled)
        })
        .map_err(|error| match error {
            BuildJobError::Store(text) if text.contains("no rows") => BuildJobError::NotFound(row_id.to_owned()),
            other => other,
        })
    }

    /// A row that has no job yet is superseded (the item's branch moved on). One that has a job is
    /// left to the R7 order rule. Returns whether it changed.
    pub fn set_superseded(&self, id: &str, reason: &str, now: i64) -> Result<bool, BuildJobError> {
        self.with(|c| {
            c.execute(
                "UPDATE approved_builds SET state='superseded', reason=?2, updated_at=?3 \
                 WHERE id=?1 AND state IN ('pending','blocked') AND job_id IS NULL",
                params![id, reason, now],
            )
            .map(|n| n > 0)
        })
    }

    /// Keep the rule-or-card decision of a waiting row current at dispatch (R12, P5).
    pub fn set_decision(&self, id: &str, rule_id: Option<&str>, now: i64) -> Result<(), BuildJobError> {
        self.with(|c| {
            c.execute(
                "UPDATE approved_builds SET rule_id=?2, needs_card=?3, updated_at=?4 \
                 WHERE id=?1 AND state IN ('pending','blocked') AND job_id IS NULL",
                params![id, rule_id, rule_id.is_none() as i64, now],
            )
            .map(|_| ())
        })
    }

    /// The Manager withdraws every request for a commit that has not started building: pending
    /// and blocked ones with no job, and ones whose job is still waiting to start, which are
    /// cancelled through the same sole-waiter rule a rejection uses (P3). A running or finished
    /// build is left alone (the Manager cancels a running one with `build_cancel`). Approvers go
    /// with the request, so only a fresh approval from a new review revives it (R1). Returns how
    /// many requests it withdrew and the jobs it cancelled, whose cards the caller closes.
    pub fn withdraw_by_manager(&self, item: &str, sha: &str, now: i64) -> Result<(usize, Vec<Job>), BuildJobError> {
        self.with(|c| {
            let tx = c.transaction()?;
            let rows: Vec<ApprovedBuild> = {
                let mut stmt = tx.prepare(&format!(
                    "SELECT {APPROVED_COLUMNS} FROM approved_builds WHERE item=?1 AND sha=?2 AND state IN ('pending','blocked','enqueued')"
                ))?;
                stmt.query_map(params![item, sha], row_approved)?.collect::<rusqlite::Result<_>>()?
            };
            let (mut withdrawn, mut cancelled) = (0, Vec::new());
            for row in rows {
                if let Some(job_id) = row.job_id.as_deref() {
                    match cancel_if_sole_waiter_tx(&tx, job_id, &row.owner_chat, now)? {
                        CancelOutcome::Cancelled => {
                            tx.execute("UPDATE approved_builds SET cancelled_by_withdraw=1 WHERE id=?1", [&row.id])?;
                            if let Some(job) = get_job(&tx, job_id)? {
                                cancelled.push(job);
                            }
                        }
                        CancelOutcome::Detached => {}
                        CancelOutcome::Running | CancelOutcome::Finished => continue,
                    }
                }
                tx.execute("DELETE FROM approved_build_approvers WHERE row_id=?1", [&row.id])?;
                set_state(&tx, &row.id, ApprovedState::Withdrawn, Some("withdrawn by the Manager"), now)?;
                withdrawn += 1;
            }
            tx.commit()?;
            Ok((withdrawn, cancelled))
        })
    }

    /// Move the row, and its waiter with the wake state it has, to a successor owner.
    pub fn repoint_owner(&self, row_id: &str, from: &str, to: &str, now: i64) -> Result<bool, BuildJobError> {
        self.with(|c| {
            let tx = c.transaction()?;
            let changed = tx.execute(
                "UPDATE approved_builds SET owner_chat=?3, wake_target=?3, updated_at=?4 WHERE id=?1 AND owner_chat=?2",
                params![row_id, from, to, now],
            )?;
            if changed == 0 {
                return Ok(false);
            }
            let job_id: Option<String> = tx
                .query_row("SELECT job_id FROM approved_builds WHERE id=?1", [row_id], |r| r.get(0))?;
            if let Some(job_id) = job_id {
                tx.execute(
                    "INSERT INTO waiters(job_id, chat_id, wake, wake_state, wake_attempts, wake_next_at) \
                     SELECT job_id, ?3, wake, wake_state, CASE WHEN wake_state='pending' THEN 0 ELSE wake_attempts END, 0 \
                       FROM waiters WHERE job_id=?1 AND chat_id=?2 \
                     ON CONFLICT(job_id, chat_id) DO UPDATE SET wake=MAX(wake, excluded.wake), \
                       wake_state=CASE WHEN waiters.wake_state='sent' OR excluded.wake_state='sent' THEN 'sent' \
                                       WHEN waiters.wake_state='pending' OR excluded.wake_state='pending' THEN 'pending' \
                                       ELSE excluded.wake_state END",
                    params![job_id, from, to],
                )?;
                tx.execute("DELETE FROM waiters WHERE job_id=?1 AND chat_id=?2", params![job_id, from])?;
            }
            tx.commit()?;
            Ok(true)
        })
    }

    /// The coordinator's explicit retry (R10). `Err` text is the refusal reason.
    #[allow(clippy::too_many_arguments)]
    pub fn retry_build(
        &self,
        item: &str,
        sha: &str,
        suite_id: &str,
        coordinator: &str,
        current: &FrozenSuite,
        op: &str,
        now: i64,
    ) -> Result<Result<(ApprovedBuild, Vec<Job>), String>, BuildJobError> {
        self.with(|c| {
            let tx = c.transaction()?;
            // The same retry again is the first retry's result.
            let earlier: Option<String> = tx
                .query_row(
                    "SELECT row_id FROM approved_build_approvers WHERE dispatch_op_id=?1",
                    [format!("retry:{op}")],
                    |r| r.get(0),
                )
                .optional()?;
            if let Some(row) = earlier.and_then(|id| get_row(&tx, &id).ok().flatten()) {
                return Ok(Ok((row, Vec::new())));
            }
            let old: Option<ApprovedBuild> = tx
                .query_row(
                    &format!(
                        "SELECT {APPROVED_COLUMNS} FROM approved_builds WHERE item=?1 AND sha=?2 AND suite_id=?3 \
                         ORDER BY generation DESC, created_at DESC LIMIT 1"
                    ),
                    params![item, sha, suite_id],
                    row_approved,
                )
                .optional()?;
            let Some(old) = old else {
                return Ok(Err("no approved build for that commit and suite".to_owned()));
            };
            if old.argv_hash != current.argv_hash || old.suite_id != current.suite_id {
                return Ok(Err("the suite changed since that approval; a new approval is needed".to_owned()));
            }
            let synthetic = Binding {
                item: old.item.clone(),
                space_id: old.space_id.clone(),
                sha: old.sha.clone(),
                repo_dir: old.repo_dir.clone(),
                reviewer_chat: coordinator.to_owned(),
                dispatch_op_id: format!("retry:{op}"),
                dispatch_started_at: now,
                owner_chat: old.owner_chat.clone(),
                branch: old.branch.clone(),
            };
            let job = match old.job_id.as_deref() {
                Some(id) => get_job(&tx, id)?,
                None => None,
            };
            let revived = match (old.state, job) {
                (ApprovedState::Withdrawn, _) => {
                    return Ok(Err("withdrawn by rejection; a fresh approval from a new review is needed".to_owned()));
                }
                (ApprovedState::Pending | ApprovedState::Blocked, _) => {
                    return Ok(Err("that approval is still waiting to be built".to_owned()));
                }
                (ApprovedState::Superseded, None) => {
                    tx.execute(
                        "UPDATE approved_builds SET state='pending', reason=NULL, order_started_at=?2, order_op=?3, \
                           flagged=NULL, updated_at=?2 WHERE id=?1",
                        params![old.id, now, synthetic.dispatch_op_id],
                    )?;
                    old.id.clone()
                }
                (_, None) => return Ok(Err("that approval has no job to retry".to_owned())),
                (_, Some(job)) => {
                    if !job.state.is_terminal() {
                        return Ok(Err("its build is still active".to_owned()));
                    }
                    if job.state == JobState::Succeeded {
                        return Ok(Err("its build succeeded; there is nothing to retry".to_owned()));
                    }
                    // Structured evidence only: a stop that never took, or a host that could not
                    // be reached to stop it. The job's reason text is never read.
                    if job.stop_unreachable || job.stop_attempts >= crate::build_jobs::MAX_STOP_ATTEMPTS {
                        return Ok(Err("the host may still be running that build; wait for it to settle".to_owned()));
                    }
                    let fresh = old.generation + 1;
                    let id = crate::new_id();
                    tx.execute(
                        "INSERT INTO approved_builds(id, item, space_id, sha, suite_id, argv_hash, generation, spec_json, \
                           repo_dir, decided_by, rule_id, needs_card, owner_chat, wake_target, state, order_started_at, \
                           order_op, created_at, updated_at) \
                         SELECT ?2, item, space_id, sha, suite_id, argv_hash, ?3, spec_json, repo_dir, decided_by, \
                           rule_id, needs_card, owner_chat, wake_target, 'pending', ?4, ?5, ?4, ?4 \
                           FROM approved_builds WHERE id=?1",
                        params![old.id, id, fresh, now, synthetic.dispatch_op_id],
                    )?;
                    // The columns above are in table order; the id and generation are swapped in.
                    id
                }
            };
            add_approver(&tx, &revived, &synthetic)?;
            let row = get_row(&tx, &revived)?.expect("revived row exists");
            let cancelled = apply_order(&tx, &row, now)?;
            let row = get_row(&tx, &revived)?.expect("revived row exists");
            tx.commit()?;
            Ok(Ok((row, cancelled)))
        })
    }
}

fn frozen_suite_tx(c: &Connection, item: &str) -> rusqlite::Result<Option<FrozenSuite>> {
    c.query_row(
        "SELECT item, space_id, suite_id, argv_hash, spec_json, frozen_by, frozen_at FROM frozen_suites WHERE item=?1",
        [item],
        |r| {
            let spec: String = r.get(4)?;
            let spec = serde_json::from_str::<FrozenSpec>(&spec).map_err(|e| {
                rusqlite::Error::FromSqlConversionFailure(4, rusqlite::types::Type::Text, Box::new(e))
            })?;
            Ok(FrozenSuite {
                item: r.get(0)?,
                space_id: r.get(1)?,
                suite_id: r.get(2)?,
                argv_hash: r.get(3)?,
                spec,
                frozen_by: r.get(5)?,
                frozen_at: r.get(6)?,
            })
        },
    )
    .optional()
}

fn approve_tx(
    tx: &Connection,
    b: &Binding,
    suite: Option<&FrozenSuite>,
    decision: Option<&Decision>,
    now: i64,
) -> rusqlite::Result<Intake> {
    // The suite the caller matched must still be the item's frozen one.
    let frozen = frozen_suite_tx(tx, &b.item)?;
    if frozen.as_ref().map(|s| (&s.suite_id, &s.argv_hash)) != suite.map(|s| (&s.suite_id, &s.argv_hash)) {
        return Ok(Intake::of(IntakeKind::SuiteChanged));
    }
    let verdict: Option<(String, Option<String>)> = tx
        .query_row(
            "SELECT outcome, row_id FROM dispatch_verdicts WHERE dispatch_op_id=?1",
            [&b.dispatch_op_id],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .optional()?;
    match verdict {
        Some((outcome, _)) if outcome == "rejected" => {
            return refuse(tx, &b.reviewer_chat, "rejected earlier", "this dispatch already rejected the commit", None, now);
        }
        Some((_, Some(row_id))) => {
            if let Some(row) = get_row(tx, &row_id)? {
                let mut out = Intake::of(IntakeKind::Recorded);
                out.job_id = row.job_id.clone();
                out.row = Some(row);
                out.replay = true;
                return Ok(out);
            }
        }
        _ => {}
    }
    let (suite_id, argv_hash) = match suite {
        Some(s) => (s.suite_id.as_str(), s.argv_hash.as_str()),
        None => ("", ""),
    };
    if suite.is_some() && decision.is_none() {
        return refuse(tx, &b.reviewer_chat, "no decision", "the engine gave no rule-or-card decision", None, now);
    }
    let existing = latest_for_k(tx, &b.item, &b.sha, suite_id, argv_hash)?;
    let mut cancelled = Vec::new();
    let target = match existing {
        Some(row) => match row.state {
            ApprovedState::Pending | ApprovedState::Blocked | ApprovedState::Enqueued => {
                if let Some(job) = row.job_id.as_deref().map(|id| get_job(tx, id)).transpose()?.flatten()
                    && job.state.is_terminal()
                {
                    return refuse(tx, &b.reviewer_chat, "already ran", "that commit and suite already ran", Some(job.id), now);
                }
                add_approver(tx, &row.id, b)?;
                row
            }
            ApprovedState::Superseded => {
                return refuse(tx, &b.reviewer_chat, "superseded", "a newer review superseded this commit", row.job_id, now);
            }
            ApprovedState::Withdrawn => {
                let job = row.job_id.as_deref().map(|id| get_job(tx, id)).transpose()?.flatten();
                match job {
                    None => {
                        let decision = decision.map(|d| (d.decided_by.clone(), d.rule_id.clone()));
                        revive(tx, &row, b, decision, now, &mut cancelled)?
                    }
                    Some(job) if !job.state.is_terminal() => {
                        tx.execute(
                            "UPDATE approved_builds SET state='enqueued', reason=NULL, flagged=NULL, \
                               order_started_at=?2, order_op=?3, cancelled_by_withdraw=0, updated_at=?4 WHERE id=?1",
                            params![row.id, b.dispatch_started_at, b.dispatch_op_id, now],
                        )?;
                        add_approver(tx, &row.id, b)?;
                        // The withdraw may have detached the owner from a shared job: it waits again.
                        tx.execute(
                            "INSERT OR IGNORE INTO waiters(job_id, chat_id, wake) VALUES(?1,?2,1)",
                            params![job.id, row.owner_chat],
                        )?;
                        let relinked = get_row(tx, &row.id)?.expect("row exists");
                        cancelled.extend(apply_order(tx, &relinked, now)?);
                        get_row(tx, &row.id)?.expect("row exists")
                    }
                    Some(job) if job.state == JobState::Cancelled && row.cancelled_by_withdraw => {
                        let fresh = insert_row(tx, b, suite, decision, row.generation + 1, now)?;
                        add_approver(tx, &fresh.id, b)?;
                        cancelled.extend(apply_order(tx, &fresh, now)?);
                        get_row(tx, &fresh.id)?.expect("row exists")
                    }
                    Some(job) => {
                        return refuse(tx, &b.reviewer_chat, "already ran", "that commit and suite already ran", Some(job.id), now);
                    }
                }
            }
        },
        None => {
            let fresh = insert_row(tx, b, suite, decision, 0, now)?;
            add_approver(tx, &fresh.id, b)?;
            cancelled.extend(apply_order(tx, &fresh, now)?);
            get_row(tx, &fresh.id)?.expect("row exists")
        }
    };
    set_verdict(tx, &b.dispatch_op_id, "approved", Some(&target.id), now)?;
    let row = get_row(tx, &target.id)?.expect("row exists");
    let mut out = Intake::of(IntakeKind::Recorded);
    out.job_id = row.job_id.clone();
    out.row = Some(row);
    out.cancelled = cancelled;
    Ok(out)
}

/// A withdrawn row with no job goes back to `pending` for a fresh approval.
fn revive(
    tx: &Connection,
    row: &ApprovedBuild,
    b: &Binding,
    decision: Option<(String, Option<String>)>,
    now: i64,
    cancelled: &mut Vec<Job>,
) -> rusqlite::Result<ApprovedBuild> {
    let (decided_by, rule_id) = match decision {
        Some((by, rule)) => (Some(by), rule),
        None => (row.decided_by.clone(), row.rule_id.clone()),
    };
    let state = if row.spec.is_some() { ApprovedState::Pending } else { ApprovedState::Blocked };
    tx.execute(
        "UPDATE approved_builds SET state=?2, reason=?3, decided_by=?4, rule_id=?5, needs_card=?6, order_started_at=?7, \
           order_op=?8, flagged=NULL, cancelled_by_withdraw=0, updated_at=?9 WHERE id=?1",
        params![
            row.id,
            state.as_str(),
            if row.spec.is_some() { None } else { Some("no frozen suite") },
            decided_by,
            rule_id,
            (row.spec.is_some() && rule_id.is_none()) as i64,
            b.dispatch_started_at,
            b.dispatch_op_id,
            now
        ],
    )?;
    add_approver(tx, &row.id, b)?;
    let revived = get_row(tx, &row.id)?.expect("row exists");
    cancelled.extend(apply_order(tx, &revived, now)?);
    Ok(get_row(tx, &row.id)?.expect("row exists"))
}

fn reject_tx(tx: &Connection, b: &Binding, now: i64) -> rusqlite::Result<Intake> {
    let earlier: Option<String> = tx
        .query_row(
            "SELECT outcome FROM dispatch_verdicts WHERE dispatch_op_id=?1",
            [&b.dispatch_op_id],
            |r| r.get(0),
        )
        .optional()?;
    if earlier.as_deref() == Some("rejected") {
        let mut out = Intake::of(IntakeKind::NoChange);
        out.replay = true;
        return Ok(out);
    }
    set_verdict(tx, &b.dispatch_op_id, "rejected", None, now)?;
    let rows: Vec<String> = {
        let mut stmt = tx.prepare("SELECT row_id FROM approved_build_approvers WHERE dispatch_op_id=?1")?;
        stmt.query_map([&b.dispatch_op_id], |r| r.get(0))?.collect::<rusqlite::Result<_>>()?
    };
    let mut out = Intake::of(IntakeKind::NoChange);
    for row_id in rows {
        tx.execute(
            "DELETE FROM approved_build_approvers WHERE row_id=?1 AND dispatch_op_id=?2",
            params![row_id, b.dispatch_op_id],
        )?;
        let left: i64 = tx.query_row(
            "SELECT COUNT(*) FROM approved_build_approvers WHERE row_id=?1",
            [&row_id],
            |r| r.get(0),
        )?;
        let Some(row) = get_row(tx, &row_id)? else { continue };
        if left > 0 || !matches!(row.state, ApprovedState::Pending | ApprovedState::Blocked | ApprovedState::Enqueued) {
            continue;
        }
        let job = row.job_id.as_deref().map(|id| get_job(tx, id)).transpose()?.flatten();
        match job {
            None => set_state(tx, &row.id, ApprovedState::Withdrawn, Some("rejected"), now)?,
            // A rejection after the build finished is flag-only.
            Some(job) if job.state.is_terminal() => {
                tx.execute(
                    "UPDATE approved_builds SET flagged='rejected after the build finished', updated_at=?2 WHERE id=?1",
                    params![row.id, now],
                )?;
                continue;
            }
            Some(job) => match cancel_if_sole_waiter_tx(tx, &job.id, &row.owner_chat, now)? {
                CancelOutcome::Cancelled => {
                    tx.execute("UPDATE approved_builds SET cancelled_by_withdraw=1 WHERE id=?1", [&row.id])?;
                    set_state(tx, &row.id, ApprovedState::Withdrawn, Some("rejected"), now)?;
                    if let Some(cancelled) = get_job(tx, &job.id)? {
                        out.cancelled.push(cancelled);
                    }
                }
                CancelOutcome::Running => {
                    tx.execute(
                        "UPDATE approved_builds SET flagged='rejected while running', updated_at=?2 WHERE id=?1",
                        params![row.id, now],
                    )?;
                    set_state(tx, &row.id, ApprovedState::Withdrawn, Some("rejected"), now)?;
                }
                CancelOutcome::Detached | CancelOutcome::Finished => {
                    set_state(tx, &row.id, ApprovedState::Withdrawn, Some("rejected"), now)?;
                }
            },
        }
        out.kind = IntakeKind::Withdrawn;
        out.row = get_row(tx, &row.id)?;
    }
    Ok(out)
}
