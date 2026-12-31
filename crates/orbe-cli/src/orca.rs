//! What Orbe's delegation needs beyond the `orca` transport.

use std::time::Duration;

use orbe_core::delegation::{ChatId, ChatStatus, Project, ReceiptId};
use orbe_core::storage::RequestId;
use orbe_orca::Turn;
use serde_json::Value;

use crate::session::{Observation, ReceiptObserver, Worktrees};

mod audit;

pub(crate) use audit::{Audit, protocol};
pub(crate) use orbe_orca::{Error, HOST};

pub(crate) struct Client {
    pub(crate) cli: orbe_orca::Client,
}

impl Client {
    pub(crate) fn local() -> Self {
        #[cfg(target_os = "macos")]
        if let Some(path) = crate::app::child_path() {
            let program = crate::app::resolve_binary("orca", path);
            return Self {
                cli: orbe_orca::Client::new(program, Some(path.to_owned())),
            };
        }
        Self {
            cli: orbe_orca::Client::local(),
        }
    }

    // An ordinary follow-up can share a chat with a tracked audit.
    // Never surface its report through the unattributed excerpt path.
    async fn excerpt(&self, chat: &ChatId) -> Result<Option<String>, Error> {
        let text = self.cli.read(chat).await?;
        Ok(text.filter(|text| !text.contains("ORBE_FINAL ")))
    }
}

impl Worktrees for Client {
    type Error = Error;

    async fn worktrees(&self) -> Result<Vec<Project>, Error> {
        let (exit, result) = self.cli.run(&["worktree", "list"]).await?;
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
        let turn = self.cli.wait(chat, request, Duration::from_secs(1)).await?;
        Ok(match (turn, audit) {
            (Turn::Failed, _) => Observation::Failed,
            (Turn::Interrupted, _) => Observation::Interrupted,
            (Turn::Refused, _) => Observation::Refused,
            (Turn::Fenced, _) => Observation::Fenced,
            (Turn::Running, None) => Observation::TimedOut,
            (Turn::Running, Some(parent)) => Observation::Audit {
                status: ChatStatus::TimedOut,
                evidence: self.audit(chat, parent).await,
            },
            (Turn::Replied { shared }, Some(parent)) => Observation::Audit {
                status: if shared {
                    ChatStatus::Shared
                } else {
                    ChatStatus::Replied
                },
                evidence: self.audit(chat, parent).await,
            },
            (Turn::Replied { shared: false }, None) => Observation::ChatReplied {
                latest_chat_report: self.excerpt(chat).await,
            },
            (Turn::Replied { shared: true }, None) => Observation::ChatShared {
                latest_chat_report: self.excerpt(chat).await,
            },
        })
    }
}

#[cfg(test)]
mod tests;
