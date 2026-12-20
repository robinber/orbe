use std::collections::VecDeque;
use std::path::Path;
use std::time::Duration;

use futures_util::{SinkExt, StreamExt};
use serde_json::{Value, json};
use tokio::net::UnixStream;
use tokio::time::timeout;
use tokio_tungstenite::tungstenite::{Message, protocol::WebSocketConfig};
use tokio_tungstenite::{WebSocketStream, client_async_with_config};

use crate::Error;

const DEADLINE: Duration = Duration::from_secs(15);
const MAX_BYTES: usize = 8 * 1024 * 1024;

/// A single writer with at most one outstanding client request.
pub(super) struct Rpc {
    socket: WebSocketStream<UnixStream>,
    next_id: u64,
    pending: VecDeque<Value>,
}

impl Rpc {
    pub(super) async fn connect(path: &Path) -> Result<Self, Error> {
        timeout(DEADLINE, async {
            let stream = UnixStream::connect(path).await?;
            let config = WebSocketConfig::default().max_message_size(Some(MAX_BYTES));
            let (socket, _) = client_async_with_config("ws://localhost/", stream, Some(config)).await?;
            let mut rpc = Self { socket, next_id: 1, pending: VecDeque::new() };
            rpc.request("initialize", json!({
                "capabilities": null, "clientInfo": {"name": "orbe", "version": env!("CARGO_PKG_VERSION")}
            })).await?;
            rpc.send(json!({"method": "initialized"})).await?;
            Ok(rpc)
        }).await?
    }

    async fn send(&mut self, message: Value) -> Result<(), Error> {
        self.socket.send(Message::text(message.to_string())).await?;
        Ok(())
    }

    async fn read(&mut self) -> Result<(Value, usize), Error> {
        loop {
            match self.socket.next().await.ok_or(Error::Disconnected)?? {
                Message::Text(text) => {
                    let value = serde_json::from_str(&text).map_err(|_| Error::Protocol)?;
                    return Ok((value, text.len()));
                }
                Message::Ping(_) | Message::Pong(_) => {}
                Message::Close(_) => return Err(Error::Disconnected),
                _ => return Err(Error::Protocol),
            }
        }
    }

    pub(super) async fn request(
        &mut self,
        method: &'static str,
        params: Value,
    ) -> Result<Value, Error> {
        timeout(DEADLINE, async {
            let id = self.next_id;
            self.next_id += 1;
            self.send(json!({"method": method, "id": id, "params": params}))
                .await?;
            let mut bytes = 0;
            loop {
                let (mut message, len) = self.read().await?;
                // Server requests use their own IDs and may precede the reply.
                if message.get("method").is_some() {
                    bytes += len;
                    if bytes > MAX_BYTES || self.pending.len() >= 1024 {
                        return Err(Error::Overflow);
                    }
                    self.pending.push_back(message);
                } else if message["id"] != id {
                    return Err(Error::Protocol);
                } else if message.get("error").is_some() {
                    return Err(Error::Rejected(method));
                } else {
                    return message
                        .get_mut("result")
                        .map(Value::take)
                        .ok_or(Error::Protocol);
                }
            }
        })
        .await?
    }

    pub(super) fn queued(&self) -> impl Iterator<Item = &Value> {
        self.pending.iter()
    }

    pub(super) async fn reply(&mut self, id: Value, result: Value) -> Result<(), Error> {
        timeout(DEADLINE, self.send(json!({"id": id, "result": result}))).await?
    }

    pub(super) async fn next(&mut self) -> Result<Value, Error> {
        if let Some(message) = self.pending.pop_front() {
            return Ok(message);
        }
        let (message, _) = self.read().await?;
        Ok(message)
    }
}

#[cfg(test)]
mod tests {
    use std::collections::{HashSet, VecDeque};
    use std::io::{ErrorKind, Read};

    use orbe_core::{Conversation, ConversationError, ThreadId, TurnId};
    use serde_json::json;
    use tokio::net::UnixStream;
    use tokio_tungstenite::{WebSocketStream, tungstenite::protocol::Role};

    use super::Rpc;
    use crate::{Approvals, Client, Decision, Error, Event};

    fn request(id: u32) -> serde_json::Value {
        json!({"method":"item/commandExecution/requestApproval","id":id,
            "params":{"threadId":"thread","turnId":"turn","itemId":"command","kind":"command",
                "environmentId":"local","command":"cat example","cwd":"/project",
                "availableDecisions":["accept","decline"]}})
    }

    async fn fixture() -> Result<(Client, UnixStream), Error> {
        let (socket, peer) = UnixStream::pair()?;
        let thread = ThreadId::new("thread")?;
        let mut conversation = Conversation::new(thread.clone(), "/project".into());
        conversation.begin(&thread, TurnId::new("turn")?)?;
        let client = Client {
            rpc: Rpc {
                socket: WebSocketStream::from_raw_socket(socket, Role::Client, None).await,
                next_id: 1,
                pending: VecDeque::new(),
            },
            conversation,
            approvals: Approvals::default(),
            terminal_seen: false,
            rejoined: false,
            streamed_items: HashSet::new(),
        };
        Ok((client, peer))
    }

    #[tokio::test]
    async fn stale_controls_and_queued_resolutions_cannot_send() -> Result<(), Error> {
        let (mut client, peer) = fixture().await?;
        let turn = TurnId::new("turn")?;
        client.rpc.pending.extend([
            request(1),
            json!({"method":"serverRequest/resolved","params":{"threadId":"thread","requestId":1}}),
            request(2),
        ]);
        let stale = TurnId::new("stale")?;
        assert!(matches!(
            client.steer(&stale, "stop").await,
            Err(Error::Conversation(ConversationError::StaleTurn))
        ));
        assert!(matches!(client.next_event().await?, Event::ApprovalPending));
        let id = client
            .approvals()
            .first()
            .ok_or(Error::Protocol)?
            .id
            .clone();
        assert!(matches!(
            client.decide(&id, Decision::AcceptOnce).await,
            Err(Error::StaleApproval)
        ));
        assert!(matches!(
            client.next_event().await?,
            Event::ApprovalResolved
        ));
        assert!(client.approvals().is_empty());
        assert!(matches!(client.next_event().await?, Event::ApprovalPending));
        client
            .rpc
            .pending
            .push_back(json!({"method":"turn/completed","params":{
                "threadId":"thread","turn":{"id":"turn","status":"interrupted"}
            }}));
        assert!(matches!(
            client.interrupt(&turn).await,
            Err(Error::Conversation(ConversationError::StaleTurn))
        ));
        assert!(matches!(client.next_event().await?, Event::Finished(..)));
        assert!(client.approvals().is_empty());
        assert!(
            matches!(peer.into_std()?.read(&mut [0]), Err(error) if error.kind() == ErrorKind::WouldBlock)
        );
        Ok(())
    }

    #[tokio::test]
    async fn cross_scope_callbacks_cannot_share_a_decision_in_either_order() -> Result<(), Error> {
        for field in ["threadId", "turnId"] {
            let mut foreign = request(7);
            foreign["params"][field] = json!("unrelated");
            foreign["params"]["command"] = json!("other command");
            let (mut client, _peer) = fixture().await?;
            client
                .rpc
                .pending
                .extend([request(7), foreign.clone(), request(8)]);
            assert!(matches!(client.next_event().await?, Event::ApprovalPending));
            let token = client
                .approvals()
                .first()
                .ok_or(Error::Protocol)?
                .id
                .clone();
            assert!(matches!(client.next_event().await, Err(Error::Protocol)));
            assert!(matches!(
                client.decide(&token, Decision::AcceptOnce).await,
                Err(Error::StaleApproval)
            ));

            let (mut client, _peer) = fixture().await?;
            client.rpc.pending.extend([
                foreign,
                request(7),
                json!({"method":"turn/completed","params":{"threadId":"thread",
                    "turn":{"id":"turn","status":"completed"}}}),
            ]);
            assert!(matches!(client.next_event().await?, Event::Finished(..)));
        }
        Ok(())
    }

    #[tokio::test]
    async fn history_can_close_controls_before_the_live_terminal_event() -> Result<(), Error> {
        use futures_util::SinkExt;
        use tokio_tungstenite::tungstenite::Message;

        let (mut client, peer) = fixture().await?;
        let mut server = WebSocketStream::from_raw_socket(peer, Role::Server, None).await;
        let turn = TurnId::new("turn")?;
        client.rpc.pending.push_back(request(7));
        assert!(matches!(client.next_event().await?, Event::ApprovalPending));
        let token = client
            .approvals()
            .first()
            .ok_or(Error::Protocol)?
            .id
            .clone();
        let finished = json!({"id":"turn","status":"completed","items":[]});
        server
            .send(Message::text(
                json!({"id":1,"result":{"data":[finished]}}).to_string(),
            ))
            .await?;
        client.history().await?;
        assert!(client.approvals().is_empty());
        assert!(matches!(
            client.decide(&token, Decision::AcceptOnce).await,
            Err(Error::StaleApproval)
        ));
        assert!(matches!(
            client.steer(&turn, "wait").await,
            Err(Error::Conversation(ConversationError::StaleTurn))
        ));
        assert!(matches!(
            client.interrupt(&turn).await,
            Err(Error::Conversation(ConversationError::StaleTurn))
        ));
        client.rpc.pending.extend([
            request(8),
            json!({"method":"turn/completed","params":{"threadId":"thread","turn":finished}}),
        ]);
        assert!(matches!(client.next_event().await?, Event::Finished(..)));
        Ok(())
    }
}
