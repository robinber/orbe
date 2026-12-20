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

    pub(super) async fn next(&mut self) -> Result<Value, Error> {
        if let Some(message) = self.pending.pop_front() {
            return Ok(message);
        }
        let (message, _) = self.read().await?;
        Ok(message)
    }
}
