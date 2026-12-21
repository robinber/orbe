use std::fmt;

use crate::storage::{RequestId, SessionId, Storage};
use crate::{ConversationError, TurnId};

identifier!(CallId, "A runtime tool call, stable across reconnects.");
identifier!(ChatId, "An Orca chat on the local host.", orca_id);
identifier!(ReceiptId, "An Orca request receipt.", orca_id);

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
    ) -> impl Future<Output = Result<Option<Delegation>, Self::Error>> + Send;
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
