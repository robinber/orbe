mod delegation;
mod projects;

use std::env;
use std::io::{self, Write};
use std::path::{Path, PathBuf};

use orbe_codex::{Client, History, Status};
use orbe_core::storage::{PendingRequest, RequestId, Session, Storage};
use orbe_core::{DispatchError, Runtime, TurnId, dispatch};
use orbe_storage::{Completion, SqliteStore};

use crate::{Options, Result};
pub(crate) use delegation::status::{DelegationStatus, Inspection, Observation, ReceiptObserver};
pub(crate) use projects::{Worktrees, same_name};

pub(super) const ASSISTANT: &str = "Library/Application Support/Orbe/Assistant";

pub(super) fn home() -> Result<PathBuf> {
    let home = PathBuf::from(env::var_os("HOME").ok_or("HOME is unset")?);
    if !home.is_absolute() {
        return Err("HOME must be an absolute path".into());
    }
    // Resolve parent aliases before creating anything. The store rejects a symlink
    // at the final directory or file and requires both to be private.
    Ok(home.canonicalize()?)
}

pub(super) fn data_directory(home: &Path, workspace: &Path) -> Result<PathBuf> {
    let directory = home.join(".orbe");
    for parent in directory.ancestors() {
        if parent == workspace || parent.join(".git").try_exists()? {
            return Err("Orbe data must live outside the workspace and Git repositories".into());
        }
    }
    Ok(directory)
}

pub(super) enum Abandon {
    Released,
    Incomplete,
    Recovered(History),
}

pub(super) struct Local {
    pub(super) assistant_home: Option<PathBuf>,
    store: SqliteStore,
    session: Option<Session>,
    preview: Option<delegation::Preview>,
    pub(super) incomplete: bool,
    #[cfg(target_os = "macos")]
    pub(super) verification: Option<(TurnId, crate::voice::search::Requirement)>,
}

impl Local {
    pub(super) async fn connect(
        options: &Options,
        workspace: &Path,
        directory: &Path,
        finder: bool,
    ) -> Result<(Self, Client, Option<History>)> {
        let store = SqliteStore::open(directory).await?;
        let session = store.load(workspace).await?;
        let saved = session.as_ref().map(|session| &session.thread);
        if let (Some(saved), Some(requested)) = (saved, &options.resume)
            && saved != requested
        {
            return Err("requested thread differs from this workspace's saved thread".into());
        }
        let resume = saved.or(options.resume.as_ref());
        let assistant_home = directory
            .parent()
            .filter(|home| workspace == home.join(ASSISTANT));
        let opened = if finder {
            let home = assistant_home.ok_or("Finder requires the private assistant directory")?;
            Client::open_finder(&options.socket, workspace, resume, home).await
        } else if assistant_home.is_some() {
            Client::open_assistant(&options.socket, workspace, resume).await
        } else {
            Client::open(&options.socket, workspace, resume).await
        };
        let (mut client, mut history) = match opened {
            Ok(opened) => opened,
            Err(error) if saved.is_some() => {
                writeln!(
                    io::stderr(),
                    "Saved thread unchanged. Check the server and socket, then reconnect."
                )?;
                return Err(error.into());
            }
            Err(error) => return Err(error.into()),
        };
        let mut local = Self {
            assistant_home: assistant_home.map(Path::to_owned),
            store,
            session,
            preview: None,
            incomplete: false,
            #[cfg(target_os = "macos")]
            verification: None,
        };
        if let Some(found) = local.recover(&mut client, None, finder).await? {
            history = Some(found);
        } else if local.incomplete {
            // The one-turn startup snapshot cannot resolve conflicting evidence.
            history = None;
        } else if let Some(session) = &local.session
            && history.as_ref().is_some_and(|turn| {
                turn.status != Status::InProgress
                    && session.last_displayed.as_ref() == Some(&turn.id)
            })
        {
            history = None;
        }
        Ok((local, client, history))
    }

    pub(super) async fn recover(
        &mut self,
        client: &mut Client,
        finished: Option<&TurnId>,
        finder: bool,
    ) -> Result<Option<History>> {
        let Some(Session {
            id: session,
            pending: Some(request),
            last_displayed,
            ..
        }) = &mut self.session
        else {
            return Ok(None);
        };
        // Only one send can be pending, so an answer already displayed ended before it.
        self.incomplete = false;
        let found = match client.recover(request, last_displayed.as_ref()).await {
            Err(
                orbe_codex::Error::AmbiguousHistory
                | orbe_codex::Error::IncompleteHistory
                | orbe_codex::Error::Rejected(..)
                | orbe_codex::Error::Conversation(
                    orbe_core::ConversationError::TurnInProgress
                    | orbe_core::ConversationError::StaleTurn,
                ),
            ) if finder => {
                self.incomplete = true;
                return Ok(None);
            }
            Ok(None) if finder && request.turn.is_some() => {
                self.incomplete = true;
                return Ok(None);
            }
            result => result?,
        };
        let Some(found) = found else {
            if request.turn.is_some() {
                return Err(
                    "acknowledged turn missing from history, reconnect to check again".into(),
                );
            }
            if client.conversation().active_turn().is_some() {
                writeln!(
                    io::stderr(),
                    "Send unconfirmed. Checking again when the active turn finishes."
                )?;
            } else {
                writeln!(
                    io::stderr(),
                    "Send unconfirmed. No matching receipt in history. Check the thread before releasing this request with /abandon {}. This does not cancel work.",
                    request.id
                )?;
            }
            return Ok(None);
        };
        if finished.is_some_and(|id| id != &found.id || found.status == Status::InProgress) {
            if finder {
                self.incomplete = true;
                return Ok(None);
            }
            return Err("history differs from the completed turn, reconnect to check again".into());
        }
        if request.turn.is_none() {
            self.store
                .acknowledge(session, &request.id, &found.id)
                .await?;
            request.turn = Some(found.id.clone());
        }
        Ok(Some(found))
    }

    // No turn if Codex refused the request. The next one can be sent right away.
    pub(super) async fn send(
        &mut self,
        client: &mut Client,
        text: &str,
        dialogue: Option<&str>,
        voice: Option<orbe_codex::WebAccess>,
    ) -> Result<Option<TurnId>> {
        let store = voice.map(|web| {
            self.store
                .for_dispatch(web != orbe_codex::WebAccess::Default)
        });
        let sent = dispatch(
            store.as_ref().unwrap_or(&self.store),
            &mut client.with_web_access(dialogue, voice.unwrap_or(orbe_codex::WebAccess::Default)),
            text,
        )
        .await;
        let (session, id, turn) = match sent {
            Err(DispatchError::Refused(_)) => {
                self.session = self.store.load(client.conversation().workspace()).await?;
                return Ok(None);
            }
            result => result?,
        };
        self.session = Some(Session {
            id: session,
            thread: client.conversation().thread_id().clone(),
            last_displayed: self.session.take().and_then(|s| s.last_displayed),
            pending: Some(PendingRequest {
                id,
                turn: Some(turn.clone()),
            }),
        });
        Ok(Some(turn))
    }

    #[cfg(target_os = "macos")]
    pub(super) async fn needs_web_proof(&self, turn: &TurnId) -> Result<bool> {
        let Some(session) = &self.session else {
            return Ok(false);
        };
        Ok(self.store.needs_web_proof(&session.id, turn).await?)
    }

    #[cfg(target_os = "macos")]
    pub(super) async fn confirm_web(&self, turn: &TurnId) -> Result<()> {
        let session = self.session.as_ref().ok_or("missing web request")?;
        self.store.confirm_web(&session.id, turn).await?;
        Ok(())
    }

    pub(super) async fn work(&self) -> Result<orbe_storage::Work> {
        match &self.session {
            Some(session) => Ok(self.store.work(&session.id).await?),
            None => Ok(orbe_storage::Work::default()),
        }
    }

    pub(super) async fn played(&self, turn: &TurnId) -> Result<()> {
        if let Some(session) = &self.session {
            self.store.played(&session.id, turn).await?;
        }
        Ok(())
    }

    pub(super) fn last_displayed(&self) -> Option<&TurnId> {
        self.session.as_ref()?.last_displayed.as_ref()
    }

    pub(super) fn unconfirmed(&self) -> bool {
        self.incomplete || self.unconfirmed_request().is_some()
    }

    pub(super) fn unconfirmed_request(&self) -> Option<&RequestId> {
        let request = self.session.as_ref()?.pending.as_ref()?;
        (!self.incomplete && request.turn.is_none()).then_some(&request.id)
    }

    pub(super) async fn abandon(
        &mut self,
        client: &mut Client,
        id: &str,
        finder: bool,
    ) -> Result<Abandon> {
        let Some(Session {
            id: session,
            pending: Some(request),
            last_displayed,
            ..
        }) = &self.session
        else {
            return Err("no unconfirmed send".into());
        };
        if request.turn.is_some() || id != request.id.as_str() {
            return Err("expected the current unconfirmed request ID".into());
        }
        let found = match client.recover(request, last_displayed.as_ref()).await {
            Err(
                orbe_codex::Error::AmbiguousHistory
                | orbe_codex::Error::IncompleteHistory
                | orbe_codex::Error::Rejected(..)
                | orbe_codex::Error::Conversation(
                    orbe_core::ConversationError::TurnInProgress
                    | orbe_core::ConversationError::StaleTurn,
                ),
            ) if finder => {
                self.incomplete = true;
                return Ok(Abandon::Incomplete);
            }
            result => result?,
        };
        if let Some(found) = found {
            if finder {
                self.store
                    .acknowledge(session, &request.id, &found.id)
                    .await?;
                if let Some(session) = &mut self.session
                    && let Some(pending) = &mut session.pending
                {
                    pending.turn = Some(found.id.clone());
                }
                return Ok(Abandon::Recovered(found));
            }
            return Err("the send now appears in history, reconnect to recover it".into());
        }
        self.store.abandon(session, &request.id).await?;
        if let Some(session) = &mut self.session {
            session.pending = None;
        }
        writeln!(
            io::stderr(),
            "Request released. Reconnect to send another message."
        )?;
        Ok(Abandon::Released)
    }

    // Only a matching pending request completes here. Other history is informational.
    pub(super) async fn displayed(&mut self, turn: &TurnId, status: Status) -> Result<bool> {
        if !self.incomplete
            && let Some(session) = &mut self.session
            && let Some(request) = &session.pending
            && request.turn.as_ref() == Some(turn)
        {
            let completion = match status {
                Status::Completed => Completion::Completed,
                Status::Interrupted => Completion::Interrupted,
                Status::Failed => Completion::Failed,
                Status::InProgress => return Ok(false),
            };
            let cursor = self
                .store
                .finish(&session.id, &request.id, turn, completion)
                .await?;
            session.pending = None;
            session.last_displayed = Some(cursor);
            return Ok(true);
        }
        Ok(false)
    }
}
