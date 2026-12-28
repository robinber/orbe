use orbe_core::TurnId;
use orbe_core::delegation::{
    CallId, ChatId, ChatStatus, Delegation, DelegationStore, Project, ReceiptId, Target,
};
use orbe_core::storage::{RequestId, SessionId};
use sqlx::Row;

use crate::{Error, SqliteStore, require_one};

impl DelegationStore for SqliteStore {
    async fn project_paths(&self, session: &SessionId) -> Result<Vec<String>, Error> {
        let paths = sqlx::query_scalar(
            "SELECT DISTINCT d.project FROM delegations d JOIN requests r ON d.parent_id = r.id
             WHERE r.session_id = ? AND d.project IS NOT NULL AND d.status != 'not_sent' LIMIT 257",
        )
        .bind(session.as_str())
        .fetch_all(&self.pool)
        .await?;
        if paths.len() > 256 {
            return Err(Error::DelegationConflict);
        }
        Ok(paths)
    }

    async fn begin_for_project(
        &self,
        session: &SessionId,
        parent: &RequestId,
        turn: &TurnId,
        call: &CallId,
        target: Target<'_>,
        project: Option<&Project>,
    ) -> Result<(), Error> {
        let chat = match target {
            Target::New => None,
            Target::FollowUp(chat) => Some(chat.as_str()),
        };
        // One atomic claim. A newer uncertain send must not expose an older chat as a fallback.
        let result = sqlx::query(
            "INSERT INTO delegations (parent_id, call_id, chat_id, project, instance_id)
             SELECT id, ?4, ?5, ?6, ?7 FROM requests
             WHERE session_id = ?1 AND id = ?2 AND turn_id = ?3 AND state = 'pending'
               AND (?5 IS NULL OR ?5 = (
                    SELECT CASE WHEN d.receipt_id IS NOT NULL AND d.status != 'fenced'
                                AND d.instance_id IS ?7 THEN d.chat_id END
                    FROM delegations d JOIN requests r ON d.parent_id = r.id
                    WHERE r.session_id = ?1 AND d.project IS ?6 AND d.status != 'not_sent'
                    ORDER BY d.id DESC LIMIT 1
               ))
             ON CONFLICT DO NOTHING",
        )
        .bind(session.as_str())
        .bind(parent.as_str())
        .bind(turn.as_str())
        .bind(call.as_str())
        .bind(chat)
        .bind(project.map(Project::path))
        .bind(project.map(|p| p.instance().as_str()))
        .execute(&self.pool)
        .await?;
        require_one(&result, Error::DelegationConflict)
    }

    async fn record_not_sent(&self, session: &SessionId, call: &CallId) -> Result<(), Error> {
        let result = sqlx::query(
            "UPDATE delegations SET status = 'not_sent', observed_at = unixepoch()
             WHERE call_id = ? AND status = 'unconfirmed'
               AND parent_id IN (SELECT id FROM requests WHERE session_id = ?)",
        )
        .bind(call.as_str())
        .bind(session.as_str())
        .execute(&self.pool)
        .await?;
        require_one(&result, Error::DelegationConflict)
    }

    async fn record_chat(
        &self,
        session: &SessionId,
        call: &CallId,
        chat: &ChatId,
    ) -> Result<(), Error> {
        let result = sqlx::query(
            "UPDATE delegations SET chat_id = ?1, observed_at = unixepoch()
             WHERE call_id = ?2 AND chat_id IS NULL AND status = 'unconfirmed'
               AND parent_id IN (SELECT id FROM requests WHERE session_id = ?3 AND state = 'pending')
               AND NOT EXISTS (SELECT 1 FROM delegations WHERE chat_id = ?1)",
        )
        .bind(chat.as_str())
        .bind(call.as_str())
        .bind(session.as_str())
        .execute(&self.pool)
        .await?;
        require_one(&result, Error::DelegationConflict)
    }

    async fn record_receipt(
        &self,
        session: &SessionId,
        call: &CallId,
        chat: &ChatId,
        receipt: &ReceiptId,
    ) -> Result<(), Error> {
        let result = sqlx::query(
            "UPDATE delegations SET receipt_id = ?, status = 'accepted', observed_at = unixepoch()
             WHERE call_id = ? AND chat_id = ? AND status = 'unconfirmed'
               AND parent_id IN (SELECT id FROM requests WHERE session_id = ?)",
        )
        .bind(receipt.as_str())
        .bind(call.as_str())
        .bind(chat.as_str())
        .bind(session.as_str())
        .execute(&self.pool)
        .await?;
        require_one(&result, Error::DelegationConflict)
    }

    async fn observe_chat(
        &self,
        session: &SessionId,
        chat: &ChatId,
        receipt: &ReceiptId,
        status: ChatStatus,
    ) -> Result<(), Error> {
        let status = match status {
            ChatStatus::TimedOut => "timed_out",
            ChatStatus::Replied => "replied",
            ChatStatus::Shared => "shared",
            ChatStatus::Failed => "failed",
            ChatStatus::Interrupted => "interrupted",
            ChatStatus::Refused => "refused",
            ChatStatus::Fenced => "fenced",
            ChatStatus::Accepted | ChatStatus::Unconfirmed => {
                return Err(Error::DelegationConflict);
            }
        };
        let result = sqlx::query(
            "UPDATE delegations SET status = ?1, observed_at = unixepoch()
             WHERE chat_id = ?2 AND receipt_id = ?3
               AND (?1 = 'fenced' OR status IN ('accepted', 'timed_out', ?1))
               AND parent_id IN (SELECT id FROM requests WHERE session_id = ?4)",
        )
        .bind(status)
        .bind(chat.as_str())
        .bind(receipt.as_str())
        .bind(session.as_str())
        .execute(&self.pool)
        .await?;
        require_one(&result, Error::DelegationConflict)
    }

    async fn latest_for_project(
        &self,
        session: &SessionId,
        path: Option<&str>,
    ) -> Result<Option<Delegation>, Error> {
        let row = sqlx::query(
            "SELECT d.parent_id, r.turn_id, d.call_id, d.chat_id, d.receipt_id, d.status, d.observed_at,
                    d.project, d.instance_id
             FROM delegations d JOIN requests r ON d.parent_id = r.id
             WHERE r.session_id = ?1 AND d.status != 'not_sent' AND (?2 IS NULL OR d.project = ?2)
             ORDER BY d.id DESC LIMIT 1",
        )
        .bind(session.as_str())
        .bind(path)
        .fetch_optional(&self.pool)
        .await?;
        row.as_ref().map(decode).transpose()
    }
}

impl SqliteStore {
    /// Retrieve the assignment made by this exact parent, even after a follow-up.
    ///
    /// # Errors
    ///
    /// Fails for a database error or invalid references.
    pub async fn assignment(
        &self,
        session: &SessionId,
        turn: &TurnId,
    ) -> Result<Option<Delegation>, Error> {
        let row = sqlx::query(
            "SELECT d.*, r.turn_id FROM delegations d JOIN requests r ON d.parent_id = r.id
             WHERE r.session_id = ? AND r.turn_id = ? AND d.status != 'not_sent'",
        )
        .bind(session.as_str())
        .bind(turn.as_str())
        .fetch_optional(&self.pool)
        .await?;
        row.as_ref().map(decode).transpose()
    }
}

pub(super) fn decode(row: &sqlx::sqlite::SqliteRow) -> Result<Delegation, Error> {
    let status = match row.try_get::<&str, _>("status")? {
        "unconfirmed" => ChatStatus::Unconfirmed,
        "accepted" => ChatStatus::Accepted,
        "timed_out" => ChatStatus::TimedOut,
        "replied" => ChatStatus::Replied,
        "shared" => ChatStatus::Shared,
        "failed" => ChatStatus::Failed,
        "interrupted" => ChatStatus::Interrupted,
        "refused" => ChatStatus::Refused,
        "fenced" => ChatStatus::Fenced,
        _ => return Err(Error::DelegationConflict),
    };
    Ok(Delegation {
        project: match (row.try_get("project")?, row.try_get("instance_id")?) {
            (Some(path), Some(instance)) => Some(Project::new(path, instance)?),
            (None, None) => None,
            _ => return Err(Error::DelegationConflict),
        },
        parent: RequestId::new(row.try_get::<String, _>("parent_id")?)?,
        turn: TurnId::new(row.try_get::<String, _>("turn_id")?)?,
        call: CallId::new(row.try_get::<String, _>("call_id")?)?,
        chat: row
            .try_get::<Option<String>, _>("chat_id")?
            .map(ChatId::new)
            .transpose()?,
        receipt: row
            .try_get::<Option<String>, _>("receipt_id")?
            .map(ReceiptId::new)
            .transpose()?,
        status,
        observed_at: row.try_get("observed_at")?,
    })
}

#[cfg(test)]
mod tests;
