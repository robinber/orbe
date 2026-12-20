use orbe_core::{ConversationError, TurnId};
use serde_json::json;

use crate::{Client, Error};

impl Client {
    pub(super) fn check_turn(&self, expected: &TurnId) -> Result<(), Error> {
        if self.terminal_seen
            || self.conversation.active_turn() != Some(expected)
            || self.rpc.queued().any(|message| {
                message["method"] == "turn/completed"
                    && message["params"]["threadId"] == self.conversation.thread_id().as_str()
                    && message["params"]["turn"]["id"] == expected.as_str()
            })
        {
            return Err(ConversationError::StaleTurn.into());
        }
        Ok(())
    }

    /// Redirect only the named active turn, without starting a replacement.
    ///
    /// # Errors
    ///
    /// Rejects stale turns, empty directions and mismatched acknowledgements.
    pub async fn steer(&mut self, expected: &TurnId, text: &str) -> Result<(), Error> {
        self.check_turn(expected)?;
        if text.trim().is_empty() {
            return Err(Error::EmptyDirection);
        }
        let reply = self
            .rpc
            .request(
                "turn/steer",
                json!({
                    "threadId": self.conversation.thread_id().as_str(),
                    "expectedTurnId": expected.as_str(),
                    "input": [{"type":"text", "text":text, "text_elements":[]}]
                }),
            )
            .await?;
        if reply["turnId"] != expected.as_str() {
            return Err(ConversationError::StaleTurn.into());
        }
        Ok(())
    }

    /// Request interruption. The turn remains active until its terminal event.
    ///
    /// # Errors
    ///
    /// Rejects stale turn IDs and failed runtime requests.
    pub async fn interrupt(&mut self, expected: &TurnId) -> Result<(), Error> {
        self.check_turn(expected)?;
        let reply = self
            .rpc
            .request(
                "turn/interrupt",
                json!({
                    "threadId": self.conversation.thread_id().as_str(),
                    "turnId": expected.as_str()
                }),
            )
            .await?;
        if !reply.is_object() {
            return Err(Error::Protocol);
        }
        Ok(())
    }
}
