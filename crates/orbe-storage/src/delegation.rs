use orbe_core::TurnId;
use orbe_core::delegation::{
    CallId, ChatId, ChatStatus, Delegation, DelegationStore, ReceiptId, Target,
};
use orbe_core::storage::{RequestId, SessionId};
use sqlx::Row;

use crate::{Error, SqliteStore, require_one};

impl DelegationStore for SqliteStore {
    async fn begin_delegation(
        &self,
        session: &SessionId,
        parent: &RequestId,
        turn: &TurnId,
        call: &CallId,
        target: Target<'_>,
    ) -> Result<(), Error> {
        let chat = match target {
            Target::New => None,
            Target::FollowUp(chat) => Some(chat.as_str()),
        };
        // One atomic claim. A newer uncertain send must not expose an older chat as a fallback.
        let result = sqlx::query(
            "INSERT INTO delegations (parent_id, call_id, chat_id)
             SELECT id, ?4, ?5 FROM requests
             WHERE session_id = ?1 AND id = ?2 AND turn_id = ?3 AND state = 'pending'
               AND (?5 IS NULL OR ?5 = (
                    SELECT CASE WHEN d.receipt_id IS NOT NULL AND d.status != 'fenced' THEN d.chat_id END
                    FROM delegations d JOIN requests r ON d.parent_id = r.id
                    WHERE r.session_id = ?1 AND d.status != 'not_sent' ORDER BY d.id DESC LIMIT 1
               ))
             ON CONFLICT DO NOTHING",
        )
        .bind(session.as_str())
        .bind(parent.as_str())
        .bind(turn.as_str())
        .bind(call.as_str())
        .bind(chat)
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

    async fn latest_delegation(&self, session: &SessionId) -> Result<Option<Delegation>, Error> {
        let row = sqlx::query(
            "SELECT d.parent_id, r.turn_id, d.call_id, d.chat_id, d.receipt_id, d.status, d.observed_at
             FROM delegations d JOIN requests r ON d.parent_id = r.id
             WHERE r.session_id = ? AND d.status != 'not_sent' ORDER BY d.id DESC LIMIT 1",
        )
        .bind(session.as_str())
        .fetch_optional(&self.pool)
        .await?;
        let Some(row) = row else { return Ok(None) };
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
        Ok(Some(Delegation {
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
        }))
    }
}

#[cfg(test)]
mod tests;
