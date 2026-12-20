//! A single persistent Codex App Server conversation over a local Unix socket.

#![forbid(unsafe_code)]

mod rpc;

use std::collections::HashSet;
use std::fmt;
use std::path::Path;

use orbe_core::{Conversation, ConversationError, ThreadId, TurnId};
use serde_json::{Value, json};

use rpc::Rpc;

/// Failures do not include server messages, prompts or raw frames.
#[derive(Debug, thiserror::Error)]
pub enum Error {
    /// The local socket could not be opened.
    #[error("cannot open the Codex Unix socket: {0}")]
    Socket(#[from] std::io::Error),
    /// The transport closed or failed.
    #[error("Codex disconnected, check the thread before retrying")]
    Disconnected,
    /// The server did not acknowledge a request in time.
    #[error("Codex timed out, check the thread before retrying")]
    Timeout,
    /// The response could not be validated.
    #[error("unexpected Codex response")]
    Protocol,
    /// The server rejected a method.
    #[error("Codex rejected {0}")]
    Rejected(&'static str),
    /// The server flooded the client while a reply was outstanding.
    #[error("too many pending Codex notifications")]
    Overflow,
    /// The server returned a different thread or workspace.
    #[error("Codex thread or workspace mismatch")]
    Mismatch,
    /// The session permissions differ from Orbe's requested policy.
    #[error("expected a read-only Codex sandbox with user approval for untrusted commands")]
    Permissions,
    /// The runtime identifier or transition is invalid.
    #[error(transparent)]
    Conversation(#[from] ConversationError),
}

impl From<tokio_tungstenite::tungstenite::Error> for Error {
    fn from(_: tokio_tungstenite::tungstenite::Error) -> Self {
        Self::Disconnected
    }
}

impl From<tokio::time::error::Elapsed> for Error {
    fn from(_: tokio::time::error::Elapsed) -> Self {
        Self::Timeout
    }
}

/// Runtime state of one turn.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Status {
    /// Running or waiting for the user.
    InProgress,
    /// The runtime finished successfully.
    Completed,
    /// The runtime stopped the turn early.
    Interrupted,
    /// The runtime failed.
    Failed,
}

impl Status {
    fn parse(turn: &Value) -> Result<Self, Error> {
        match turn["status"].as_str() {
            Some("inProgress") => Ok(Self::InProgress),
            Some("completed") => Ok(Self::Completed),
            Some("interrupted") => Ok(Self::Interrupted),
            Some("failed") => Ok(Self::Failed),
            _ => Err(Error::Protocol),
        }
    }
}

/// Most recent turn when resuming an existing conversation.
pub struct History {
    /// Runtime turn identifier.
    pub id: TurnId,
    /// Last verified state.
    pub status: Status,
    /// Last recorded agent message.
    pub reply: Option<String>,
}

impl fmt::Debug for History {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("History")
            .field("id", &self.id)
            .field("status", &self.status)
            .finish_non_exhaustive()
    }
}

/// A notification belonging to the attached turn.
pub enum Event {
    /// Assistant output, possibly a single fragment.
    Text(String),
    /// A server request needs a decision. Detaching leaves it unanswered.
    ApprovalPending,
    /// A terminal status.
    Finished(TurnId, Status),
}

impl fmt::Debug for Event {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Text(_) => f.write_str("Text(..)"),
            Self::ApprovalPending => f.write_str("ApprovalPending"),
            Self::Finished(id, status) => {
                f.debug_tuple("Finished").field(id).field(status).finish()
            }
        }
    }
}

fn string(value: &Value) -> Result<&str, Error> {
    value.as_str().ok_or(Error::Protocol)
}

fn verify(thread: &Value, cwd: &str, expected: Option<&ThreadId>) -> Result<ThreadId, Error> {
    let id = ThreadId::new(string(&thread["id"])?)?;
    if expected.is_some_and(|expected| *expected != id)
        || thread["cwd"] != cwd
        || thread["ephemeral"] != false
    {
        return Err(Error::Mismatch);
    }
    Ok(id)
}

/// An initialized, thread-bound connection. Drop it to detach without interrupting.
pub struct Client {
    rpc: Rpc,
    conversation: Conversation,
    // A resumed turn may already be partway through its first live message.
    rejoined: bool,
    streamed_items: HashSet<String>,
}

impl fmt::Debug for Client {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Client")
            .field("thread", self.conversation.thread_id())
            .finish_non_exhaustive()
    }
}

impl Client {
    /// Open a fresh persistent thread or reattach to an exact ID in a canonical workspace.
    ///
    /// # Errors
    ///
    /// Refuses mismatched IDs, workspaces, effective permissions and malformed replies.
    pub async fn open(
        socket: &Path,
        workspace: &Path,
        resume: Option<&ThreadId>,
    ) -> Result<(Self, Option<History>), Error> {
        let cwd = workspace.to_str().ok_or(Error::Mismatch)?;
        let mut rpc = Rpc::connect(socket).await?;
        let opened = if let Some(id) = resume {
            let read = rpc
                .request("thread/read", json!({"threadId": id.as_str()}))
                .await?;
            verify(&read["thread"], cwd, resume)?;
            rpc.request(
                "thread/resume",
                json!({"threadId": id.as_str(), "excludeTurns": true}),
            )
            .await?
        } else {
            rpc.request(
                "thread/start",
                json!({
                    "cwd": cwd, "ephemeral": false, "sandbox": "read-only",
                    "approvalPolicy": "untrusted", "approvalsReviewer": "user"
                }),
            )
            .await?
        };
        let id = verify(&opened["thread"], cwd, resume)?;
        if opened["cwd"] != cwd {
            return Err(Error::Mismatch);
        }
        if opened["sandbox"]["type"] != "readOnly"
            || opened["sandbox"]["networkAccess"] != false
            || opened["approvalPolicy"] != "untrusted"
            || opened["approvalsReviewer"] != "user"
        {
            return Err(Error::Permissions);
        }
        let mut client = Self {
            rpc,
            conversation: Conversation::new(id, workspace.to_owned()),
            rejoined: false,
            streamed_items: HashSet::new(),
        };
        let history = if resume.is_some() {
            client.restore().await?
        } else {
            None
        };
        Ok((client, history))
    }

    async fn restore(&mut self) -> Result<Option<History>, Error> {
        let thread = self.conversation.thread_id().clone();
        let response = self.rpc.request("thread/turns/list", json!({
            "threadId": thread.as_str(), "itemsView": "full", "sortDirection": "desc", "limit": 1
        })).await?;
        let Some(turn) = response["data"].as_array().ok_or(Error::Protocol)?.first() else {
            return Ok(None);
        };
        let id = TurnId::new(string(&turn["id"])?)?;
        let status = Status::parse(turn)?;
        let reply = turn["items"]
            .as_array()
            .ok_or(Error::Protocol)?
            .iter()
            .rev()
            .find(|item| item["type"] == "agentMessage")
            .map(|item| string(&item["text"]).map(str::to_owned))
            .transpose()?;
        self.conversation.begin(&thread, id.clone())?;
        if status == Status::InProgress {
            self.rejoined = true;
        } else {
            self.conversation.finish(&thread, &id)?;
        }
        Ok(Some(History { id, status, reply }))
    }

    /// The selected thread and its current turn.
    #[must_use]
    pub fn conversation(&self) -> &Conversation {
        &self.conversation
    }

    /// Send a new user message once and wait for its runtime acknowledgement.
    ///
    /// # Errors
    ///
    /// Refuses overlapping turns. On transport errors, detach and verify history before retrying.
    pub async fn start_turn(&mut self, text: &str) -> Result<TurnId, Error> {
        if self.conversation.active_turn().is_some() {
            return Err(ConversationError::TurnInProgress.into());
        }
        let thread = self.conversation.thread_id().clone();
        let response = self.rpc.request("turn/start", json!({
            "threadId": thread.as_str(), "input": [{"type": "text", "text": text, "text_elements": []}]
        })).await?;
        let id = TurnId::new(string(&response["turn"]["id"])?)?;
        self.conversation.begin(&thread, id.clone())?;
        Ok(id)
    }

    /// Read output from the current turn, ignoring unrelated or stale notifications.
    /// The socket retains partial WebSocket frames across cancelled reads.
    ///
    /// # Errors
    ///
    /// Returns an error if the connection fails or an active notification is invalid.
    pub async fn next_event(&mut self) -> Result<Event, Error> {
        loop {
            let message = self.rpc.next().await?;
            let method = string(&message["method"])?;
            let params = &message["params"];
            let Some(turn) = self.conversation.active_turn() else {
                continue;
            };
            let thread = self.conversation.thread_id();
            let id = if method == "turn/completed" {
                &params["turn"]["id"]
            } else {
                &params["turnId"]
            };
            if params["threadId"] != thread.as_str() || id != turn.as_str() {
                continue;
            }
            if message.get("id").is_some() {
                return Ok(Event::ApprovalPending);
            }
            match method {
                "item/agentMessage/delta" if !self.rejoined => {
                    let delta = string(&params["delta"])?;
                    if !delta.is_empty() {
                        let item = string(&params["itemId"])?;
                        if !self.streamed_items.contains(item) {
                            self.streamed_items.insert(item.to_owned());
                        }
                        return Ok(Event::Text(delta.to_owned()));
                    }
                }
                "item/completed" if params["item"]["type"] == "agentMessage" => {
                    self.rejoined = false;
                    let item = &params["item"];
                    if !self.streamed_items.remove(string(&item["id"])?) {
                        return Ok(Event::Text(string(&item["text"])?.to_owned()));
                    }
                }
                "turn/completed" => {
                    let status = Status::parse(&params["turn"])?;
                    if status == Status::InProgress {
                        return Err(Error::Protocol);
                    }
                    let (thread, turn) = (thread.clone(), turn.clone());
                    self.conversation.finish(&thread, &turn)?;
                    self.rejoined = false;
                    self.streamed_items.clear();
                    return Ok(Event::Finished(turn, status));
                }
                _ => {}
            }
        }
    }
}
