//! SQLite persistence for Orbe. Only references and send state cross this boundary.

#![forbid(unsafe_code)]

mod delegation;

use orbe_core::storage::{PendingRequest, RequestId, Session, SessionId, Storage};
use orbe_core::{Conversation, ConversationError, ThreadId, TurnId};
use sqlx::sqlite::{SqliteConnectOptions, SqlitePoolOptions, SqliteQueryResult};
use sqlx::{Row, SqlitePool};
use std::io;
use std::os::unix::ffi::OsStringExt;
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};
use tokio::fs;

/// Failures opening the store or applying a session transition.
#[derive(Debug, thiserror::Error)]
pub enum Error {
    /// A workspace or data path could not be accessed.
    #[error("cannot access the workspace or local storage: {0}")]
    Io(#[from] io::Error),
    /// The data directory or database is shared or redirects elsewhere.
    #[error("Orbe needs a private directory and database without symlinks")]
    InsecurePath,
    /// The schema was created by a different version of Orbe.
    #[error("unsupported Orbe database version {0}")]
    Schema(i64),
    /// The database could not execute a statement or commit a transaction.
    #[error("local database error: {0}")]
    Database(#[from] sqlx::Error),
    /// Stored data did not pass the normal identifier checks.
    #[error("invalid stored identifier: {0}")]
    InvalidId(#[from] ConversationError),
    /// A workspace or runtime thread already has a session.
    #[error("the workspace or thread is already bound to a session")]
    AlreadyBound,
    /// A prior send has no known receipt or its result has not been shown.
    #[error("recover the pending request before sending another")]
    Pending,
    /// A receipt or terminal event no longer matches the open request.
    #[error("the pending request has changed, reload the session")]
    StaleRequest,
    /// The call was already handled, or its parent, target or receipt changed.
    #[error("delegation already recorded or no longer current, check its status")]
    DelegationConflict,
}

/// One local Orbe database. Each client serializes its writes through a single connection.
#[derive(Debug)]
pub struct SqliteStore {
    pool: SqlitePool,
    check_web_policy: bool,
}

impl SqliteStore {
    /// Open a dedicated data directory outside the project, creating it if needed.
    ///
    /// # Errors
    ///
    /// Fails for insecure files, inaccessible storage or unsupported schema versions.
    pub async fn open(directory: &Path) -> Result<Self, Error> {
        let options = SqliteConnectOptions::new()
            .filename(private_database(directory).await?)
            .foreign_keys(true);
        let pool = SqlitePoolOptions::new()
            .max_connections(1)
            .connect_with(options)
            .await?;

        // Serialize the version check and migration across concurrent first launches.
        let mut tx = pool.begin_with("BEGIN IMMEDIATE").await?;
        let version: i64 = sqlx::query_scalar("PRAGMA user_version")
            .fetch_one(&mut *tx)
            .await?;
        if !(0..=4).contains(&version) {
            return Err(Error::Schema(version));
        }
        if version == 0 {
            sqlx::raw_sql(include_str!("../migrations/0001.sql"))
                .execute(&mut *tx)
                .await?;
        }
        if version < 2 {
            sqlx::raw_sql(include_str!("../migrations/0002.sql"))
                .execute(&mut *tx)
                .await?;
        }
        if version < 3 {
            sqlx::raw_sql(include_str!("../migrations/0003.sql"))
                .execute(&mut *tx)
                .await?;
        }
        if version < 4 {
            sqlx::raw_sql(include_str!("../migrations/0004.sql"))
                .execute(&mut *tx)
                .await?;
        }
        tx.commit().await?;
        Ok(Self {
            pool,
            check_web_policy: false,
        })
    }

    /// Share the same database while scoping the web policy check to this dispatch.
    #[must_use]
    pub fn for_dispatch(&self, check_web_policy: bool) -> Self {
        Self {
            pool: self.pool.clone(),
            check_web_policy,
        }
    }

    /// Return whether a web check is required but still lacks proof.
    ///
    /// # Errors
    ///
    /// Fails if SQLite cannot identify the exact request.
    pub async fn needs_web_proof(&self, session: &SessionId, turn: &TurnId) -> Result<bool, Error> {
        Ok(sqlx::query_scalar(
            "SELECT web_verified IS 0 FROM requests WHERE session_id = ? AND turn_id = ?",
        )
        .bind(session.as_str())
        .bind(turn.as_str())
        .fetch_one(&self.pool)
        .await?)
    }

    /// Allow replay only after the completed turn's web activity has been checked.
    ///
    /// # Errors
    ///
    /// Fails for a missing, unfinished or ordinary request or a database error.
    pub async fn confirm_web(&self, session: &SessionId, turn: &TurnId) -> Result<(), Error> {
        let saved = sqlx::query(
            "UPDATE requests SET web_verified = 1, updated_at = unixepoch()
                WHERE session_id = ? AND turn_id = ? AND state = 'finished' AND web_verified = 0",
        )
        .bind(session.as_str())
        .bind(turn.as_str())
        .execute(&self.pool)
        .await?;
        require_one(&saved, Error::StaleRequest)
    }
}

async fn private_database(directory: &Path) -> Result<PathBuf, Error> {
    fs::DirBuilder::new()
        .mode(0o700)
        .recursive(true)
        .create(directory)
        .await?;
    let dir = fs::symlink_metadata(directory).await?;
    if !dir.is_dir() || dir.mode() & 0o077 != 0 {
        return Err(Error::InsecurePath);
    }

    let path = fs::canonicalize(directory).await?.join("orbe.sqlite3");
    if let Err(error) = fs::OpenOptions::new()
        .create_new(true)
        .write(true)
        .mode(0o600)
        .open(&path)
        .await
        && error.kind() != io::ErrorKind::AlreadyExists
    {
        return Err(error.into());
    }
    let file = fs::symlink_metadata(&path).await?;
    if !file.is_file() || file.nlink() != 1 || file.mode() & 0o077 != 0 {
        return Err(Error::InsecurePath);
    }
    Ok(path)
}

async fn project_key(workspace: &Path) -> io::Result<Vec<u8>> {
    let path = fs::canonicalize(workspace).await?;
    if !fs::metadata(&path).await?.is_dir() {
        return Err(io::ErrorKind::NotADirectory.into());
    }
    // Preserve Unix path bytes even if a directory name is not UTF-8.
    Ok(path.into_os_string().into_vec())
}

fn require_one(result: &SqliteQueryResult, conflict: Error) -> Result<(), Error> {
    if result.rows_affected() != 1 {
        return Err(conflict);
    }
    Ok(())
}

impl Storage for SqliteStore {
    type Error = Error;

    async fn load(&self, workspace: &Path) -> Result<Option<Session>, Error> {
        let row = sqlx::query(
            "SELECT s.id, s.thread_id, s.last_displayed, r.id AS request_id, r.turn_id
             FROM sessions s LEFT JOIN requests r
             ON r.session_id = s.id AND r.state = 'pending'
             WHERE s.workspace = ? AND s.runtime = 'codex'",
        )
        .bind(project_key(workspace).await?)
        .fetch_optional(&self.pool)
        .await?;
        let Some(row) = row else { return Ok(None) };
        let request: Option<String> = row.try_get("request_id")?;
        let pending = match request {
            None => None,
            Some(id) => Some(PendingRequest {
                id: RequestId::new(id)?,
                turn: row
                    .try_get::<Option<String>, _>("turn_id")?
                    .map(TurnId::new)
                    .transpose()?,
            }),
        };
        Ok(Some(Session {
            id: SessionId::new(row.try_get::<String, _>("id")?)?,
            thread: ThreadId::new(row.try_get::<String, _>("thread_id")?)?,
            last_displayed: row
                .try_get::<Option<String>, _>("last_displayed")?
                .map(TurnId::new)
                .transpose()?,
            pending,
        }))
    }

    async fn record_intent(
        &self,
        conversation: &Conversation,
    ) -> Result<(SessionId, RequestId), Error> {
        let workspace = project_key(conversation.workspace()).await?;
        let thread = conversation.thread_id().as_str();
        let mut tx = self.pool.begin().await?;
        sqlx::query(
            "INSERT INTO sessions (workspace, runtime, thread_id) VALUES (?, 'codex', ?)
             ON CONFLICT DO NOTHING",
        )
        .bind(&workspace)
        .bind(thread)
        .execute(&mut *tx)
        .await?;
        let id: String = sqlx::query_scalar(
            "SELECT id FROM sessions WHERE workspace = ? AND runtime = 'codex' AND thread_id = ?",
        )
        .bind(workspace)
        .bind(thread)
        .fetch_optional(&mut *tx)
        .await?
        .ok_or(Error::AlreadyBound)?;
        let session = SessionId::new(id)?;
        // RETURNING yields a row before commit. No send is safe until commit succeeds.
        let id: String = sqlx::query_scalar(
            "INSERT INTO requests (session_id) VALUES (?)
             ON CONFLICT (session_id) WHERE state = 'pending' DO NOTHING RETURNING id",
        )
        .bind(session.as_str())
        .fetch_optional(&mut *tx)
        .await?
        .ok_or(Error::Pending)?;
        let request = RequestId::new(id)?;
        if self.check_web_policy {
            let marked = sqlx::query("UPDATE requests SET web_verified = 0 WHERE id = ?")
                .bind(request.as_str())
                .execute(&mut *tx)
                .await?;
            require_one(&marked, Error::StaleRequest)?;
        }
        tx.commit().await?;
        Ok((session, request))
    }

    async fn acknowledge(
        &self,
        session: &SessionId,
        request: &RequestId,
        turn: &TurnId,
    ) -> Result<(), Error> {
        let result = sqlx::query(
            "UPDATE requests SET turn_id = ?, updated_at = unixepoch()
             WHERE session_id = ? AND id = ? AND turn_id IS NULL AND state = 'pending'",
        )
        .bind(turn.as_str())
        .bind(session.as_str())
        .bind(request.as_str())
        .execute(&self.pool)
        .await?;
        require_one(&result, Error::StaleRequest)
    }

    async fn abandon(&self, session: &SessionId, request: &RequestId) -> Result<(), Error> {
        let result = sqlx::query(
            "UPDATE requests SET state = 'abandoned', updated_at = unixepoch()
             WHERE session_id = ? AND id = ? AND turn_id IS NULL AND state = 'pending'",
        )
        .bind(session.as_str())
        .bind(request.as_str())
        .execute(&self.pool)
        .await?;
        require_one(&result, Error::StaleRequest)
    }

    async fn finish_displayed(
        &self,
        session: &SessionId,
        request: &RequestId,
        turn: &TurnId,
    ) -> Result<(), Error> {
        let mut tx = self.pool.begin().await?;
        let result = sqlx::query(
            "UPDATE requests SET state = 'finished', updated_at = unixepoch()
             WHERE session_id = ? AND id = ? AND turn_id = ? AND state = 'pending'",
        )
        .bind(session.as_str())
        .bind(request.as_str())
        .bind(turn.as_str())
        .execute(&mut *tx)
        .await?;
        require_one(&result, Error::StaleRequest)?;
        let result = sqlx::query("UPDATE sessions SET last_displayed = ? WHERE id = ?")
            .bind(turn.as_str())
            .bind(session.as_str())
            .execute(&mut *tx)
            .await?;
        require_one(&result, Error::StaleRequest)?;
        tx.commit().await?;
        Ok(())
    }
}

#[cfg(test)]
mod tests;
