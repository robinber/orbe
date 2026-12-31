//! Bounded access to the local `orca` command line.
//!
//! Losing a response can leave the action in effect. Never retry a mutation or
//! treat a chat reply as worker completion.

#![forbid(unsafe_code)]

use std::ffi::OsString;
use std::io;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::time::Duration;

use orbe_core::ConversationError;
use orbe_core::delegation::{ChatId, Project, ReceiptId};
use serde_json::Value;
use tokio::io::AsyncReadExt;
use tokio::process::Command;
use tokio::time::timeout;

/// The only Orca host this crate talks to.
pub const HOST: &str = "local";
const MAX_OUTPUT: u64 = 1024 * 1024;
const MAX_WAIT: u64 = 600;

/// Why an Orca command produced no usable result.
#[derive(Debug, thiserror::Error)]
pub enum Error {
    /// Orca returned an identifier that cannot be passed back safely.
    #[error("invalid Orca identifier")]
    InvalidId(#[source] ConversationError),
    /// The workspace cannot be named on the command line.
    #[error("Orca requires an absolute UTF-8 workspace path")]
    Workspace,
    /// The message is empty, too long or contains NUL.
    #[error("Orca requires nonempty text without NUL, up to 64 KiB")]
    Input,
    /// The program never started, so the command had no effect.
    #[error("cannot start the Orca CLI")]
    Spawn(#[source] io::Error),
    /// The connection to the process failed.
    #[error("Orca CLI communication failed")]
    Io(#[from] io::Error),
    /// The process outlived its deadline and was killed.
    #[error("Orca CLI timed out")]
    Timeout,
    /// The process wrote more than the limit and was killed.
    #[error("Orca CLI response exceeded 1 MiB")]
    Overflow,
    /// Orca has no such workspace or chat.
    #[error("this folder or chat is not open in Orca")]
    NotFound,
    /// The CLI could not reach the application.
    #[error("Orca is not answering, check that it is running")]
    Unavailable,
    /// The response is malformed, incomplete, unsuccessful or about something else.
    #[error("could not verify the Orca response")]
    Unproven,
}

/// What a bounded wait established about the turn that took a message.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Turn {
    /// Still queued or running when the wait ended.
    Running,
    /// The turn succeeded.
    Replied {
        /// Other messages joined the turn, so no reply belongs to this one alone.
        shared: bool,
    },
    /// The turn failed.
    Failed,
    /// The turn was interrupted.
    Interrupted,
    /// The agent refused the message before any turn.
    Refused,
    /// The conversation was replaced.
    Fenced,
}

/// One agent Orca already supervises on this machine, whoever started it.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct Seen {
    /// Orca session, when the conversation has one. Titles and positions change.
    pub id: Option<String>,
    /// Agent product, such as `claude` or `codex`.
    pub agent: String,
    /// Orca's own state name: `working`, `blocked`, `waiting` or `done`.
    pub state: String,
    /// Conversation title.
    pub title: String,
    /// Display name of the workspace, not a path.
    pub workspace: String,
    /// Last assistant message as shortened by Orca.
    pub message: Option<String>,
}

/// One local folder open in Orca.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct Worktree {
    /// Folder and registration.
    pub project: Project,
    /// Shared by every worktree of a repository.
    pub repo: Option<String>,
    /// Name shown in Orca.
    pub title: Option<String>,
    /// The repository's own checkout rather than an extra worktree.
    pub main: bool,
}

/// Runs one `orca` process per call. Dropping a call kills its process, which
/// does not undo an action Orca already accepted.
#[derive(Clone, Debug)]
pub struct Client {
    program: PathBuf,
    path: Option<OsString>,
    deadline: Duration,
}

impl Client {
    /// Use the `orca` found on the inherited `PATH`.
    #[must_use]
    pub fn local() -> Self {
        Self::new("orca".into(), None)
    }

    /// Use this program, with `path` replacing the inherited `PATH` when given.
    #[must_use]
    pub fn new(program: PathBuf, path: Option<OsString>) -> Self {
        Self {
            program,
            path,
            deadline: Duration::from_secs(10),
        }
    }

    /// Start an empty structured chat. The caller supplies a canonical workspace.
    ///
    /// # Errors
    ///
    /// Rejects a relative or non-UTF-8 path before starting anything. Any error
    /// other than [`Error::Workspace`] or [`Error::Spawn`] can leave a chat behind.
    pub async fn launch(&self, agent: &str, workspace: &Path) -> Result<ChatId, Error> {
        let path = workspace
            .to_str()
            .filter(|_| workspace.is_absolute())
            .ok_or(Error::Workspace)?;
        let (exit, result) = self
            .run(&[
                "agent",
                "launch",
                "--agent",
                agent,
                "--surface",
                "chat",
                "--worktree",
                &format!("path:{path}"),
            ])
            .await?;
        let worktree = result["worktreeId"]
            .as_str()
            .and_then(|id| id.split_once("::"));
        if exit != 0
            || !matches!(worktree, Some((repo, target)) if !repo.is_empty() && target == path)
            || result["outcome"]["kind"] != "structured"
            || result["receipt"]
                .get("mode")
                .is_some_and(|mode| mode != "structured")
        {
            return Err(Error::Unproven);
        }
        ChatId::new(
            result["outcome"]["sessionId"]
                .as_str()
                .ok_or(Error::Unproven)?,
        )
        .map_err(Error::InvalidId)
    }

    /// Use the same exact chat target for an assignment and every follow-up.
    ///
    /// # Errors
    ///
    /// Rejects unusable text before starting anything. Any error other than
    /// [`Error::Input`] or [`Error::Spawn`] can follow a delivered message.
    pub async fn send(&self, chat: &ChatId, text: &str) -> Result<ReceiptId, Error> {
        self.deliver(chat, text, &[]).await
    }

    /// Send a message that stops the running turn and starts a new one.
    ///
    /// # Errors
    ///
    /// Fails like [`Self::send`].
    pub async fn steer(&self, chat: &ChatId, text: &str) -> Result<ReceiptId, Error> {
        self.deliver(chat, text, &["--now"]).await
    }

    async fn deliver(
        &self,
        chat: &ChatId,
        text: &str,
        options: &[&str],
    ) -> Result<ReceiptId, Error> {
        if text.len() > 64 * 1024 || text.trim().is_empty() || text.contains('\0') {
            return Err(Error::Input);
        }
        let target = format!("orca_session_id:{chat}");
        // Orca treats a separate value starting with '-' as another option.
        let text = format!("--text={text}");
        let command = [&["agent", "send", &target, &text], options].concat();
        let (exit, result) = self.run(&command).await?;
        let receipt = &result["receipt"];
        if exit != 0
            || result["status"] != "accepted"
            || receipt["kind"] != "chat"
            || receipt["orcaSessionId"] != chat.as_str()
            || receipt["chat"]
                .get("sessionId")
                .is_some_and(|id| id != chat.as_str())
            || result["mutation"]
                .get("requestId")
                .is_some_and(|id| id != &receipt["requestId"])
            || result["mutation"]["replayed"] == true
        {
            return Err(Error::Unproven);
        }
        ReceiptId::new(receipt["requestId"].as_str().ok_or(Error::Unproven)?)
            .map_err(Error::InvalidId)
    }

    /// Wait for the turn that took this message to end. Orca counts whole seconds
    /// from 1 to 600, so `limit` is rounded down and kept in that range.
    ///
    /// # Errors
    ///
    /// Fails if Orca is unavailable or cannot tie an outcome to both identifiers.
    pub async fn wait(
        &self,
        chat: &ChatId,
        request: &ReceiptId,
        limit: Duration,
    ) -> Result<Turn, Error> {
        let seconds = limit.as_secs().clamp(1, MAX_WAIT);
        let (exit, result) = self
            .run_within(
                &[
                    "agent",
                    "wait",
                    request.as_str(),
                    "--timeout",
                    &seconds.to_string(),
                ],
                Duration::from_secs(seconds) + self.deadline,
            )
            .await?;
        if result["requestId"] != request.as_str() || result["orcaSessionId"] != chat.as_str() {
            return Err(Error::Unproven);
        }
        match (exit, result["status"].as_str()) {
            (2, Some("timed_out")) => Ok(Turn::Running),
            (1, Some("refused")) => Ok(Turn::Refused),
            (1, Some("fenced")) => Ok(Turn::Fenced),
            (0, Some("done")) => match (result["turn"].as_str(), result["outcome"].as_str()) {
                (Some("own"), Some("success")) => Ok(Turn::Replied { shared: false }),
                (Some("shared"), Some("success")) => Ok(Turn::Replied { shared: true }),
                (Some("own"), Some("failed")) => Ok(Turn::Failed),
                (Some("own"), Some("interrupted")) => Ok(Turn::Interrupted),
                _ => Err(Error::Unproven),
            },
            _ => Err(Error::Unproven),
        }
    }

    /// Read the last message of a finished turn when the assistant wrote it.
    /// It can answer another request sent to the same chat.
    ///
    /// # Errors
    ///
    /// Fails if Orca is unavailable or returns another conversation.
    pub async fn read(&self, chat: &ChatId) -> Result<Option<String>, Error> {
        let result = self.history(chat, "20").await?;
        if result["state"] != "done" {
            return Ok(None);
        }
        Ok(entries(&result)?
            .iter()
            .rev()
            .find(|entry| entry["kind"] == "message")
            .filter(|entry| entry["role"] == "assistant")
            .and_then(said))
    }

    /// Read the reply to one message whose turn has just ended. Returns nothing if
    /// another message came before the reply, or if the message cannot be found.
    ///
    /// `alone` says that no other message joined the turn and that it ended just now.
    /// A page without any user message then holds the end of this turn.
    ///
    /// # Errors
    ///
    /// Fails if Orca is unavailable or returns another conversation.
    pub async fn reply(
        &self,
        chat: &ChatId,
        message: &str,
        alone: bool,
    ) -> Result<Option<String>, Error> {
        let result = self.history(chat, "100").await?;
        let whole = alone && result["state"] == "done";
        let entries = entries(&result)?;
        let by = |entry: &Value, role: &str| entry["kind"] == "message" && entry["role"] == role;
        let sent = entries.iter().rposition(|entry| {
            by(entry, "user")
                && entry["text"]
                    .as_str()
                    .is_some_and(|text| text.trim() == message.trim())
        });
        let start = match sent {
            Some(sent) => sent + 1,
            // A turn with many tool calls pushes its own request out of the page.
            None if whole && !entries.iter().any(|entry| by(entry, "user")) => 0,
            None => return Ok(None),
        };
        Ok(entries[start..]
            .iter()
            .take_while(|entry| !by(entry, "user"))
            .filter(|entry| by(entry, "assistant"))
            .filter_map(said)
            .last())
    }

    async fn history(&self, chat: &ChatId, limit: &str) -> Result<Value, Error> {
        let target = format!("orca_session_id:{chat}");
        let (exit, result) = self
            .run(&["agent", "read", &target, "--limit", limit])
            .await?;
        if exit != 0 || result["kind"] != "chat" || result["orcaSessionId"] != chat.as_str() {
            return Err(Error::Unproven);
        }
        Ok(result)
    }

    /// List the local agents known to Orca without contacting any of them.
    ///
    /// # Errors
    ///
    /// Fails if Orca is unavailable or returns an incomplete or unexpected list.
    pub async fn agents(&self) -> Result<Vec<Seen>, Error> {
        let (exit, result) = self.run(&["agent", "list"]).await?;
        if exit != 0 || result["truncated"] != false {
            return Err(Error::Unproven);
        }
        result["agents"]
            .as_array()
            .and_then(|rows| rows.iter().map(seen).collect())
            .ok_or(Error::Unproven)
    }

    /// List the local folders open in Orca, without archived or bare ones.
    ///
    /// # Errors
    ///
    /// Fails if Orca is unavailable or returns an incomplete or unexpected list.
    pub async fn worktrees(&self) -> Result<Vec<Worktree>, Error> {
        let (exit, result) = self.run(&["worktree", "list"]).await?;
        if exit != 0 {
            return Err(Error::Unproven);
        }
        worktrees(&result)
    }

    /// Run one command and return its exit code with the verified local result.
    /// A nonzero code can still carry a meaningful result.
    ///
    /// # Errors
    ///
    /// Fails if the process cannot run, exceeds its limits or reports no success.
    pub async fn run(&self, args: &[&str]) -> Result<(i32, Value), Error> {
        self.run_within(args, self.deadline).await
    }

    async fn run_within(&self, args: &[&str], deadline: Duration) -> Result<(i32, Value), Error> {
        let mut command = Command::new(&self.program);
        if let Some(path) = &self.path {
            command.env("PATH", path);
        }
        let mut child = command
            .args(args)
            .args(["--environment", HOST, "--json"])
            .stdin(Stdio::null())
            .stderr(Stdio::null())
            .stdout(Stdio::piped())
            .kill_on_drop(true)
            .spawn()
            .map_err(Error::Spawn)?;
        let mut bytes = Vec::new();
        let response = timeout(deadline, async {
            let mut stdout = child
                .stdout
                .take()
                .ok_or(Error::Unproven)?
                .take(MAX_OUTPUT + 1);
            stdout.read_to_end(&mut bytes).await?;
            if stdout.limit() == 0 {
                return Err(Error::Overflow);
            }
            Ok(child.wait().await?)
        })
        .await
        .unwrap_or(Err(Error::Timeout));
        if response.is_err() {
            child.kill().await?;
        }
        let exit = response?.code().ok_or(Error::Unproven)?;
        // Do not surface stderr, parser excerpts or unsolicited error messages.
        let mut envelope: Value = serde_json::from_slice(&bytes).map_err(|_| Error::Unproven)?;
        if envelope["ok"] != true
            || !envelope["result"].is_object()
            || envelope["result"]
                .get("environment")
                .is_some_and(|host| host != HOST)
            || envelope["_meta"]
                .get("environment")
                .is_some_and(|host| host != HOST)
        {
            return Err(match envelope["error"]["code"].as_str() {
                Some("selector_not_found") => Error::NotFound,
                Some("runtime_unavailable") => Error::Unavailable,
                _ => Error::Unproven,
            });
        }
        Ok((exit, envelope["result"].take()))
    }
}

fn entries(result: &Value) -> Result<&Vec<Value>, Error> {
    result["entries"].as_array().ok_or(Error::Unproven)
}

fn said(entry: &Value) -> Option<String> {
    let text = entry["text"].as_str()?;
    (!text.trim().is_empty()).then(|| text.to_owned())
}

fn worktrees(result: &Value) -> Result<Vec<Worktree>, Error> {
    let rows = result["worktrees"].as_array().ok_or(Error::Unproven)?;
    let scope = &result["hostScope"];
    if rows.len() > 1024
        || result["truncated"] != false
        || result["totalCount"] != rows.len()
        || !scope["hostIds"]
            .as_array()
            .is_some_and(|ids| ids.iter().any(|id| id == HOST))
        || !scope["omittedHostIds"]
            .as_array()
            .is_some_and(Vec::is_empty)
    {
        return Err(Error::Unproven);
    }
    let mut open = Vec::new();
    for row in rows {
        if row["hostId"].as_str().ok_or(Error::Unproven)? != HOST
            || row["isArchived"].as_bool().ok_or(Error::Unproven)?
            || row["isBare"].as_bool().ok_or(Error::Unproven)?
        {
            continue;
        }
        let project = Project::new(
            row["path"].as_str().ok_or(Error::Unproven)?,
            row["instanceId"].as_str().ok_or(Error::Unproven)?,
        )
        .map_err(Error::InvalidId)?;
        open.push(Worktree {
            project,
            repo: row["repoId"].as_str().map(str::to_owned),
            title: row["displayName"].as_str().map(str::to_owned),
            main: row["isMainWorktree"] != false,
        });
    }
    Ok(open)
}

fn seen(row: &Value) -> Option<Seen> {
    let field = |key: &str| row[key].as_str().map(str::to_owned);
    Some(Seen {
        id: field("orcaSessionId"),
        agent: field("agent")?,
        state: field("state")?,
        title: field("title")?,
        workspace: field("workspace")?,
        message: match &row["lastAssistantMessage"] {
            Value::Null => None,
            message => Some(message.as_str()?.to_owned()),
        },
    })
}

#[cfg(test)]
mod tests;
