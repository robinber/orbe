//! One local Orca chat. Losing a response can leave the action in effect.
//! Never retry a mutation here or treat a chat reply as worker completion.

use std::io;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::time::Duration;

use orbe_core::delegation::{ChatId, ChatStatus, Project, ReceiptId};
use orbe_core::storage::RequestId;
use serde_json::Value;
use tokio::io::AsyncReadExt;
use tokio::process::Command;
use tokio::time::timeout;

use crate::session::{Observation, ReceiptObserver, Worktrees};

mod audit;

pub(crate) use audit::{Audit, protocol};

pub(crate) const HOST: &str = "local";
const MAX_OUTPUT: u64 = 1024 * 1024;

#[derive(Debug, thiserror::Error)]
pub(crate) enum Error {
    #[error("invalid Orca identifier")]
    InvalidId(#[source] orbe_core::ConversationError),
    #[error("Orca requires an absolute UTF-8 workspace path")]
    Workspace,
    #[error("Orca requires nonempty text without NUL, up to 64 KiB")]
    Input,
    #[error("cannot start the Orca CLI")]
    Spawn(#[source] io::Error),
    #[error("Orca CLI communication failed")]
    Io(#[from] io::Error),
    #[error("Orca CLI timed out")]
    Timeout,
    #[error("Orca CLI response exceeded 1 MiB")]
    Overflow,
    #[error("could not verify the Orca response")]
    Unproven,
}

pub(crate) struct Client {
    program: PathBuf,
    deadline: Duration,
}

impl Client {
    pub(crate) fn local() -> Self {
        Self {
            program: "orca".into(),
            deadline: Duration::from_secs(10),
        }
    }

    /// The caller supplies the canonical workspace already checked by Orbe.
    pub(crate) async fn launch(&self, workspace: &Path) -> Result<ChatId, Error> {
        let path = workspace
            .to_str()
            .filter(|_| workspace.is_absolute())
            .ok_or(Error::Workspace)?;
        let (exit, result) = self
            .run(&[
                "agent",
                "launch",
                "--agent",
                "codex",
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
    pub(crate) async fn send(&self, chat: &ChatId, text: &str) -> Result<ReceiptId, Error> {
        if text.len() > 64 * 1024 || text.trim().is_empty() || text.contains('\0') {
            return Err(Error::Input);
        }
        let target = format!("orca_session_id:{}", chat.as_str());
        // Orca treats a separate value starting with '-' as another option.
        let (exit, result) = self
            .run(&["agent", "send", &target, &format!("--text={text}")])
            .await?;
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
}

impl Worktrees for Client {
    type Error = Error;

    async fn worktrees(&self) -> Result<Vec<Project>, Error> {
        let (exit, result) = self.run(&["worktree", "list"]).await?;
        if exit != 0 {
            return Err(Error::Unproven);
        }
        worktrees(&result)
    }
}

fn worktrees(result: &Value) -> Result<Vec<Project>, Error> {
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
    let mut projects = Vec::new();
    for row in rows {
        if row["hostId"].as_str().ok_or(Error::Unproven)? != HOST
            || row["isArchived"].as_bool().ok_or(Error::Unproven)?
            || row["isBare"].as_bool().ok_or(Error::Unproven)?
        {
            continue;
        }
        projects.push(
            Project::new(
                row["path"].as_str().ok_or(Error::Unproven)?,
                row["instanceId"].as_str().ok_or(Error::Unproven)?,
            )
            .map_err(Error::InvalidId)?,
        );
    }
    Ok(projects)
}

impl ReceiptObserver for Client {
    type Error = Error;

    async fn observe(
        &self,
        chat: &ChatId,
        request: &ReceiptId,
        audit: Option<&RequestId>,
    ) -> Result<Observation<Error>, Error> {
        let (exit, result) = self
            .run(&["agent", "wait", request.as_str(), "--timeout", "1"])
            .await?;
        if result["requestId"] != request.as_str() || result["orcaSessionId"] != chat.as_str() {
            return Err(Error::Unproven);
        }
        match (exit, result["status"].as_str()) {
            (2, Some("timed_out")) => match audit {
                Some(parent) => Ok(Observation::Audit {
                    status: ChatStatus::TimedOut,
                    evidence: self.audit(chat, parent).await,
                }),
                None => Ok(Observation::TimedOut),
            },
            (1, Some("refused")) => Ok(Observation::Refused),
            (1, Some("fenced")) => Ok(Observation::Fenced),
            (0, Some("done")) => match (result["turn"].as_str(), result["outcome"].as_str()) {
                (Some(turn @ ("own" | "shared")), Some("success")) if audit.is_some() => {
                    let parent = audit.ok_or(Error::Unproven)?;
                    Ok(Observation::Audit {
                        status: if turn == "own" {
                            ChatStatus::Replied
                        } else {
                            ChatStatus::Shared
                        },
                        evidence: self.audit(chat, parent).await,
                    })
                }
                (Some("own"), Some("success")) => Ok(Observation::ChatReplied {
                    latest_chat_report: self.read(chat).await,
                }),
                (Some("shared"), Some("success")) => Ok(Observation::ChatShared {
                    latest_chat_report: self.read(chat).await,
                }),
                (Some("own"), Some("failed")) => Ok(Observation::Failed),
                (Some("own"), Some("interrupted")) => Ok(Observation::Interrupted),
                _ => Err(Error::Unproven),
            },
            _ => Err(Error::Unproven),
        }
    }
}

impl Client {
    async fn read(&self, chat: &ChatId) -> Result<Option<String>, Error> {
        let target = format!("orca_session_id:{}", chat.as_str());
        let (exit, result) = self
            .run(&["agent", "read", &target, "--limit", "20"])
            .await?;
        if exit != 0 || result["kind"] != "chat" || result["orcaSessionId"] != chat.as_str() {
            return Err(Error::Unproven);
        }
        if result["state"] != "done" {
            return Ok(None);
        }
        let entries = result["entries"].as_array().ok_or(Error::Unproven)?;
        Ok(entries
            .iter()
            .rev()
            .find(|entry| entry["kind"] == "message")
            .filter(|entry| entry["role"] == "assistant")
            .and_then(|entry| entry["text"].as_str())
            // An ordinary follow-up can share a chat with a tracked audit.
            // Never surface its report through the unattributed excerpt path.
            .filter(|text| !text.trim().is_empty() && !text.contains("ORBE_FINAL "))
            .map(str::to_owned))
    }

    async fn run(&self, args: &[&str]) -> Result<(i32, Value), Error> {
        let mut command = Command::new(&self.program);
        #[cfg(target_os = "macos")]
        if let Some(path) = crate::app::child_path() {
            if self.program == Path::new("orca") {
                command = Command::new(crate::app::resolve_binary("orca", path));
            }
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
        let response = timeout(self.deadline, async {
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
            return Err(Error::Unproven);
        }
        Ok((exit, envelope["result"].take()))
    }
}

#[cfg(test)]
mod tests;
