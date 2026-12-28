use orbe_core::TurnId;
use orbe_core::delegation::{Delegation, ReportState};
use orbe_core::storage::{RequestId, SessionId};
use sqlx::Row;

use crate::{Error, SqliteStore, delegation, require_one};

/// How an acknowledged Codex turn ended, independent of any delegation.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Completion {
    /// Codex finished normally.
    Completed,
    /// Codex reported failure.
    Failed,
    /// The turn stopped early.
    Interrupted,
}

/// Last direct request that could not yield a verified result.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Issue {
    /// The send was rejected before a turn started.
    Refused,
    /// The turn failed.
    Failed,
    /// The turn stopped early.
    Interrupted,
    /// The web policy has not been verified for this turn.
    Unverified,
}

/// A read-only view of the session. No answers, assignments or reports.
#[derive(Debug, Default)]
pub struct Work {
    /// Direct replies and verified audit reports awaiting playback, oldest request first.
    /// Each parent identifies at most one result in this session.
    pub replies: Vec<TurnId>,
    /// Independent handoffs, including lost receipts and shared turns.
    pub assignments: Vec<Delegation>,
    /// Failure of the latest request, if any.
    pub issue: Option<Issue>,
    /// More references remain in storage than this bounded snapshot can show.
    pub truncated: bool,
}

impl SqliteStore {
    pub(super) async fn release(
        &self,
        session: &SessionId,
        request: &RequestId,
        refused: bool,
    ) -> Result<(), Error> {
        let result = sqlx::query(
            "UPDATE requests SET state = 'abandoned', playback = NULL, outcome = ?, updated_at = unixepoch()
             WHERE session_id = ? AND id = ? AND turn_id IS NULL AND state = 'pending'",
        )
        .bind(refused.then_some("refused"))
        .bind(session.as_str())
        .bind(request.as_str())
        .execute(&self.pool)
        .await?;
        require_one(&result, Error::StaleRequest)
    }

    /// Save a terminal observation and return the most recent displayed turn.
    /// Both changes are committed in the same transaction.
    ///
    /// # Errors
    ///
    /// Fails for a stale request, a mismatched turn or a database error.
    pub async fn finish(
        &self,
        session: &SessionId,
        request: &RequestId,
        turn: &TurnId,
        completion: Completion,
    ) -> Result<TurnId, Error> {
        let mut tx = self.pool.begin().await?;
        let result = sqlx::query(
            "UPDATE requests SET state = 'finished', outcome = ?1, updated_at = unixepoch(),
               playback = CASE WHEN playback = 'played' THEN playback
                  WHEN ?1 = 'completed' AND NOT EXISTS
                  (SELECT 1 FROM delegations WHERE parent_id = requests.id) THEN playback END
             WHERE session_id = ?2 AND id = ?3 AND turn_id = ?4 AND state = 'pending'",
        )
        .bind(match completion {
            Completion::Completed => "completed",
            Completion::Failed => "failed",
            Completion::Interrupted => "interrupted",
        })
        .bind(session.as_str())
        .bind(request.as_str())
        .bind(turn.as_str())
        .execute(&mut *tx)
        .await?;
        require_one(&result, Error::StaleRequest)?;
        // Recovering an older receipt must not make it the latest reply.
        let cursor: String = sqlx::query_scalar(
            "UPDATE sessions SET last_displayed = CASE WHEN EXISTS (
               SELECT 1 FROM requests WHERE session_id = ?1 AND turn_id = sessions.last_displayed
                 AND state = 'finished' AND rowid > (SELECT rowid FROM requests WHERE id = ?2)
             ) THEN last_displayed ELSE ?3 END WHERE id = ?1 RETURNING last_displayed",
        )
        .bind(session.as_str())
        .bind(request.as_str())
        .bind(turn.as_str())
        .fetch_optional(&mut *tx)
        .await?
        .ok_or(Error::StaleRequest)?;
        let cursor = TurnId::new(cursor)?;
        tx.commit().await?;
        Ok(cursor)
    }

    /// Return all pending direct replies and independently tracked assignments.
    ///
    /// # Errors
    ///
    /// Fails for invalid stored references or a database error.
    pub async fn work(&self, session: &SessionId) -> Result<Work, Error> {
        let rows = sqlx::query(
            "SELECT r.turn_id, r.outcome, r.playback, r.web_verified IS 0 AS unverified,
                    r.rowid = (SELECT max(rowid) FROM requests WHERE session_id = ?1) AS latest, d.*
             FROM requests r LEFT JOIN delegations d ON r.id = d.parent_id
             WHERE r.session_id = ?1 AND (latest OR
               (r.state = 'finished' AND r.playback = 'pending' AND r.outcome = 'completed')
               OR (d.tracked = 1 AND d.status != 'not_sent'))
             ORDER BY r.rowid DESC LIMIT 257",
        )
        .bind(session.as_str())
        .fetch_all(&self.pool)
        .await?;
        let mut work = Work {
            truncated: rows.len() > 256,
            ..Work::default()
        };
        for row in rows.into_iter().take(256).rev() {
            let latest = row.try_get::<bool, _>("latest")?;
            let outcome = row.try_get::<Option<&str>, _>("outcome")?;
            let unverified = row.try_get::<bool, _>("unverified")?;
            let status = row.try_get::<Option<&str>, _>("status")?;
            if latest {
                work.issue = match outcome {
                    Some("failed") => Some(Issue::Failed),
                    Some("refused") => Some(Issue::Refused),
                    Some("interrupted") => Some(Issue::Interrupted),
                    Some("completed") if unverified => Some(Issue::Unverified),
                    _ if status == Some("not_sent") => Some(Issue::Failed),
                    _ => None,
                };
            }
            if let Some(status) = status {
                if status != "not_sent" && row.try_get::<bool, _>("tracked")? {
                    let assignment = delegation::decode(&row)?;
                    // A delegated turn can never be a direct reply. Existing version 6
                    // reports have NULL playback and remain available for manual reading.
                    if assignment.report == Some(ReportState::Ready)
                        && assignment.progress.is_some()
                        && row.try_get::<Option<&str>, _>("playback")? != Some("played")
                    {
                        work.replies.push(assignment.turn.clone());
                    }
                    work.assignments.push(assignment);
                }
            } else if outcome == Some("completed")
                && !unverified
                && row.try_get::<Option<&str>, _>("playback")? == Some("pending")
            {
                work.replies
                    .push(TurnId::new(row.try_get::<String, _>("turn_id")?)?);
            }
        }
        Ok(work)
    }

    /// Record a completed playback without moving the latest displayed turn.
    ///
    /// # Errors
    ///
    /// Fails on database errors. Duplicate or stale notifications are harmless.
    pub async fn played(&self, session: &SessionId, turn: &TurnId) -> Result<(), Error> {
        sqlx::query(
            "UPDATE requests SET playback = 'played', updated_at = unixepoch()
             WHERE session_id = ? AND turn_id = ? AND playback IS NOT 'played'
               AND ((playback = 'pending' AND outcome = 'completed' AND web_verified IS NOT 0
                     AND NOT EXISTS (SELECT 1 FROM delegations WHERE parent_id = requests.id))
                 OR EXISTS (SELECT 1 FROM delegations d WHERE d.parent_id = requests.id
                     AND d.report = 'ready' AND d.run_id IS NOT NULL AND d.completed = d.total
                     AND d.status IN ('replied', 'shared')))",
        )
        .bind(session.as_str())
        .bind(turn.as_str())
        .execute(&self.pool)
        .await?;
        Ok(())
    }
}
