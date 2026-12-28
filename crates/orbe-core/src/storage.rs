use crate::{Conversation, ConversationError, ThreadId, TurnId};
use std::fmt;
use std::path::Path;

identifier!(SessionId, "A local conversation record.");
identifier!(
    RequestId,
    "A local intent, also sent as a client message ID for history correlation."
);

/// A send that must be reconciled before another can start.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct PendingRequest {
    /// Correlation alone does not guarantee at-most-once execution.
    pub id: RequestId,
    /// Absent when the runtime may have received the request but no receipt was saved.
    pub turn: Option<TurnId>,
}

/// The references needed to restore a conversation in a verified workspace.
#[derive(Debug, Eq, PartialEq)]
pub struct Session {
    /// Local identity shared by this session's requests.
    pub id: SessionId,
    /// Resume this exact thread.
    pub thread: ThreadId,
    /// Last terminal turn whose result was shown to the user.
    pub last_displayed: Option<TurnId>,
    /// Uncertain send or acknowledged turn without a displayed result.
    pub pending: Option<PendingRequest>,
}

/// Durable references only. The runtime keeps the transcript.
pub trait Storage {
    /// Storage failures, including concurrent or stale transitions.
    type Error: std::error::Error + Send + Sync + 'static;

    /// Look up the session for the canonical project directory.
    fn load(
        &self,
        workspace: &Path,
    ) -> impl Future<Output = Result<Option<Session>, Self::Error>> + Send;

    /// Bind the verified conversation on first use and commit its sole open intent.
    fn record_intent(
        &self,
        conversation: &Conversation,
    ) -> impl Future<Output = Result<(SessionId, RequestId), Self::Error>> + Send;

    /// Attach the receipt obtained directly or through verified history.
    fn acknowledge(
        &self,
        session: &SessionId,
        request: &RequestId,
        turn: &TurnId,
    ) -> impl Future<Output = Result<(), Self::Error>> + Send;

    /// Close a send that the runtime refused, or an unknown one after explicit user
    /// confirmation. Never resend it.
    fn abandon(
        &self,
        session: &SessionId,
        request: &RequestId,
    ) -> impl Future<Output = Result<(), Self::Error>> + Send;

    /// Release a send explicitly refused before a turn began. Stores can
    /// distinguish this from a manual release of an uncertain send.
    fn refuse(
        &self,
        session: &SessionId,
        request: &RequestId,
    ) -> impl Future<Output = Result<(), Self::Error>> + Send {
        self.abandon(session, request)
    }

    /// Close the acknowledged turn and advance the cursor after successful output.
    fn finish_displayed(
        &self,
        session: &SessionId,
        request: &RequestId,
        turn: &TurnId,
    ) -> impl Future<Output = Result<(), Self::Error>> + Send;
}
