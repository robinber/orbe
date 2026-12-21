use crate::storage::{RequestId, SessionId, Storage};
use crate::{Conversation, TurnId};

/// The part of an agent runtime that can start a turn on the attached thread.
pub trait Runtime {
    /// A rejected send, transport failure or invalid acknowledgement.
    type Error: std::error::Error + Send + Sync + 'static;

    /// The verified workspace and thread for this connection.
    fn conversation(&self) -> &Conversation;

    /// Whether a failed send proves that no turn started. When in doubt, return false.
    fn refused(error: &Self::Error) -> bool;

    /// Send once, tagging the user message for later history lookup.
    fn start_turn(
        &mut self,
        text: &str,
        request: &RequestId,
    ) -> impl Future<Output = Result<TurnId, Self::Error>> + Send;
}

/// The last confirmed step of an unsuccessful dispatch.
#[derive(Debug, thiserror::Error)]
pub enum DispatchError<S, R> {
    /// The runtime was never called.
    #[error("request not sent: {0}")]
    Intent(#[source] S),
    /// The runtime declined the request before starting a turn. The intent is closed.
    #[error("request refused, no turn started: {0}")]
    Refused(#[source] R),
    /// The runtime declined the request, but the open intent could not be closed.
    #[error("request refused, but it is still pending locally: {0}")]
    Release(#[source] S),
    /// The send may have reached the runtime.
    #[error("send unconfirmed, reconnect to check history: {0}")]
    Send(#[source] R),
    /// The runtime started work, but the local receipt could not be saved.
    #[error("could not save the receipt, reconnect to check history: {0}")]
    Receipt(#[source] S),
}

/// Commit an intent, send once and persist the exact turn before returning.
///
/// # Errors
///
/// Failures after the intent is committed leave it open for recovery, except for an
/// explicit refusal. Never retry a send automatically, even if the caller was
/// cancelled during the dispatch.
pub async fn dispatch<S: Storage, R: Runtime>(
    store: &S,
    runtime: &mut R,
    text: &str,
) -> Result<(SessionId, RequestId, TurnId), DispatchError<S::Error, R::Error>> {
    let (session, request) = store
        .record_intent(runtime.conversation())
        .await
        .map_err(DispatchError::Intent)?;
    let turn = match runtime.start_turn(text, &request).await {
        Ok(turn) => turn,
        Err(error) if R::refused(&error) => {
            store
                .abandon(&session, &request)
                .await
                .map_err(DispatchError::Release)?;
            return Err(DispatchError::Refused(error));
        }
        Err(error) => return Err(DispatchError::Send(error)),
    };
    store
        .acknowledge(&session, &request, &turn)
        .await
        .map_err(DispatchError::Receipt)?;
    Ok((session, request, turn))
}
