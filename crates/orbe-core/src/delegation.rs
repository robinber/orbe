use std::fmt;
use std::path::Path;

use crate::storage::{RequestId, SessionId, Storage};
use crate::{ConversationError, TurnId};

identifier!(CallId, "A runtime tool call, stable across reconnects.");
identifier!(ChatId, "An Orca chat on the local host.", orca_id);
identifier!(ReceiptId, "An Orca request receipt.", orca_id);
identifier!(
    InstanceId,
    "A registered local Orca worktree instance.",
    orca_id
);

identifier!(RunId, "A local Orca orchestration run.", run_id);

fn run_id(id: &str) -> bool {
    id.strip_prefix("run_").is_some_and(|suffix| {
        suffix.len() == 12
            && suffix
                .bytes()
                .all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
    })
}

/// A report is meaningful only for an explicitly orchestrated assignment.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ReportState {
    /// No evidence of both a complete task list and a matching final report.
    Waiting,
    /// The coordinator's report and the completed task list were both observed.
    Ready,
}

/// Last verified counts for one local run. Tasks can be added after launch.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct Progress {
    /// Immutable run reference.
    pub run: RunId,
    /// Number of distinct tasks in the full list.
    pub total: u32,
    /// Tasks with a completion date and a result.
    pub completed: u32,
    /// Tasks that failed, including cancellations.
    pub failed: u32,
    /// Tasks waiting for an obstacle to be removed.
    pub blocked: u32,
}

/// A project selected independently of the conversation's working directory.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct Project {
    path: String,
    instance: InstanceId,
}

impl Project {
    /// Validate a local worktree reference. The adapter verifies its registration on disk.
    ///
    /// # Errors
    ///
    /// Rejects invalid identifiers, relative paths, traversal and unsafe display characters.
    pub fn new(path: &str, instance: &str) -> Result<Self, ConversationError> {
        if !Path::new(path).is_absolute()
            || path.len() > 4096
            || path.split('/').skip(1).any(|s| matches!(s, "" | "." | ".."))
            || path.chars().any(|c| c.is_control()
                || matches!(c, '\u{061c}' | '\u{200e}'..='\u{200f}' | '\u{202a}'..='\u{202e}' | '\u{2066}'..='\u{2069}'))
        {
            return Err(ConversationError::InvalidId);
        }
        Ok(Self {
            path: path.to_owned(),
            instance: InstanceId::new(instance)?,
        })
    }

    /// Absolute registered directory as passed to Orca.
    #[must_use]
    pub fn path(&self) -> &str {
        &self.path
    }

    /// Directory name used for short spoken requests.
    #[must_use]
    pub fn name(&self) -> &str {
        self.path
            .rsplit_once('/')
            .map_or(&self.path, |(_, name)| name)
    }

    /// Stable registration identity, distinct from a possibly reused path.
    #[must_use]
    pub fn instance(&self) -> &InstanceId {
        &self.instance
    }
}

// These identifiers also cross a command-line boundary, including on recovery.
fn orca_id(id: &str) -> bool {
    !id.starts_with('-')
        && id
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_'))
}

/// The exact destination approved by the user.
#[derive(Clone, Copy, Debug)]
pub enum Target<'a> {
    /// Start a dedicated chat.
    New,
    /// Reuse this chat only while it is still the session's last confirmed target.
    FollowUp(&'a ChatId),
}

/// Last verified chat state. No variant implies that a worker finished.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ChatStatus {
    /// Intent committed, no receipt saved.
    Unconfirmed,
    /// Orca acknowledged the request.
    Accepted,
    /// The last bounded wait expired for this receipt.
    TimedOut,
    /// The chat completed its own turn successfully.
    Replied,
    /// The chat completed a turn shared with other messages.
    Shared,
    /// The chat turn failed.
    Failed,
    /// The chat turn was interrupted.
    Interrupted,
    /// Orca refused the request.
    Refused,
    /// Orca fenced the request.
    Fenced,
}

/// References to one assignment or follow-up. Never replay a missing receipt.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct Delegation {
    /// Explicit local worktree when the parent conversation has no default project.
    pub project: Option<Project>,
    /// The local user request that authorized a single assignment.
    pub parent: RequestId,
    /// The acknowledged conversation turn that requested this assignment.
    pub turn: TurnId,
    /// Original runtime tool call.
    pub call: CallId,
    /// Absent if creation of a new chat was never confirmed.
    pub chat: Option<ChatId>,
    /// Absent if delivery may have occurred without a saved receipt.
    pub receipt: Option<ReceiptId>,
    /// Absent for ordinary messages and receipts from earlier versions.
    pub report: Option<ReportState>,
    /// Full task-list evidence, independent of the last chat observation.
    pub progress: Option<Progress>,
    /// Unix timestamp in seconds of the last verified task list.
    pub progress_at: Option<i64>,
    /// Last confirmed chat state.
    pub status: ChatStatus,
    /// Unix timestamp in seconds of the most recent saved observation.
    pub observed_at: i64,
}

/// Durable handoff to the local Orca CLI. The caller owns approvals and I/O.
pub trait DelegationStore: Storage {
    /// Commit once per parent and call, before launching or sending. On error do neither.
    fn begin_delegation(
        &self,
        session: &SessionId,
        parent: &RequestId,
        turn: &TurnId,
        call: &CallId,
        target: Target<'_>,
    ) -> impl Future<Output = Result<(), Self::Error>> + Send {
        self.begin_for_project(session, parent, turn, call, target, None)
    }

    /// Atomically bind an approved target to its project, or to the CLI workspace.
    fn begin_for_project(
        &self,
        session: &SessionId,
        parent: &RequestId,
        turn: &TurnId,
        call: &CallId,
        target: Target<'_>,
        project: Option<&Project>,
    ) -> impl Future<Output = Result<(), Self::Error>> + Send;

    /// Preserve the claim when the first external command provably could not start.
    /// The call stays unique and does not displace the previous target.
    fn record_not_sent(
        &self,
        session: &SessionId,
        call: &CallId,
    ) -> impl Future<Output = Result<(), Self::Error>> + Send;

    /// Save a newly created chat before sending. Existing targets cannot be replaced.
    fn record_chat(
        &self,
        session: &SessionId,
        call: &CallId,
        chat: &ChatId,
    ) -> impl Future<Output = Result<(), Self::Error>> + Send;

    /// Attach the exact send receipt to its intended chat.
    fn record_receipt(
        &self,
        session: &SessionId,
        call: &CallId,
        chat: &ChatId,
        receipt: &ReceiptId,
    ) -> impl Future<Output = Result<(), Self::Error>> + Send;

    /// Save a verified wait result. Only a fence can supersede an earlier
    /// terminal outcome, permanently revoking the chat as a follow-up target.
    fn observe_chat(
        &self,
        session: &SessionId,
        chat: &ChatId,
        receipt: &ReceiptId,
        status: ChatStatus,
    ) -> impl Future<Output = Result<(), Self::Error>> + Send;

    /// Return the newest possible delivery, including an intent with a lost receipt.
    fn latest_delegation(
        &self,
        session: &SessionId,
    ) -> impl Future<Output = Result<Option<Delegation>, Self::Error>> + Send {
        self.latest_for_project(session, None)
    }

    /// Restrict the latest delivery to a directory. Always check its instance before reuse.
    fn latest_for_project(
        &self,
        session: &SessionId,
        path: Option<&str>,
    ) -> impl Future<Output = Result<Option<Delegation>, Self::Error>> + Send;

    /// Directories with an accepted or possibly delivered assignment in this conversation.
    fn project_paths(
        &self,
        session: &SessionId,
    ) -> impl Future<Output = Result<Vec<String>, Self::Error>> + Send;
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cli_identifiers_are_bounded_and_cannot_be_options_or_selectors() {
        for id in [
            "",
            "-h",
            "--environment=other",
            "x:y",
            "a\nb",
            &"x".repeat(257),
        ] {
            assert!(ChatId::new(id).is_err());
            assert!(ReceiptId::new(id).is_err());
        }
        assert_eq!(ChatId::new("x-y_1").unwrap().as_str(), "x-y_1");
    }
}
