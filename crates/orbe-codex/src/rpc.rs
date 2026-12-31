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
const MAX_BACKLOG: usize = 8 * 1024 * 1024;
// A reply can hold every item of a turn, including command output, in a single frame.
const MAX_MESSAGE: usize = 64 * 1024 * 1024;

/// A single writer with at most one outstanding client request.
pub(super) struct Rpc {
    socket: WebSocketStream<UnixStream>,
    next_id: u64,
    pending: VecDeque<(Value, usize)>,
    buffered_bytes: usize,
}

impl Rpc {
    pub(super) async fn connect(path: &Path) -> Result<Self, Error> {
        timeout(DEADLINE, async {
            let stream = UnixStream::connect(path).await?;
            let config = WebSocketConfig::default()
                .max_message_size(Some(MAX_MESSAGE))
                .max_frame_size(Some(MAX_MESSAGE));
            let (socket, _) =
                client_async_with_config("ws://localhost/", stream, Some(config)).await?;
            let mut rpc = Self {
                socket,
                next_id: 1,
                pending: VecDeque::new(),
                buffered_bytes: 0,
            };
            rpc.request(
                "initialize",
                json!({
                    "capabilities": {"experimentalApi": true, "requestAttestation": false},
                    "clientInfo": {"name": "orbe", "version": env!("CARGO_PKG_VERSION")}
                }),
            )
            .await?;
            rpc.send(json!({"method": "initialized"})).await?;
            Ok(rpc)
        })
        .await?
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
            loop {
                let (mut message, len) = self.read().await?;
                // Server requests use their own IDs and may precede the reply.
                if message.get("method").is_some() {
                    self.buffer(message, len)?;
                } else if message["id"] != id {
                    return Err(Error::Protocol);
                } else if let Some(error) = message.get("error") {
                    return Err(Error::Rejected(method, error["code"].as_i64()));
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

    fn buffer(&mut self, message: Value, bytes: usize) -> Result<(), Error> {
        // Bound the live unread backlog across successive RPCs.
        if bytes > MAX_BACKLOG - self.buffered_bytes || self.pending.len() >= 1024 {
            return Err(Error::Overflow);
        }
        self.buffered_bytes += bytes;
        self.pending.push_back((message, bytes));
        Ok(())
    }

    pub(super) async fn drain_ready(&mut self) -> Result<(), Error> {
        // The socket may have become readable while another operation ran.
        // Allow one reactor tick for readiness, retaining partial WebSocket frames.
        while let Ok(frame) = timeout(Duration::from_millis(1), self.read()).await {
            let (message, bytes) = frame?;
            if !message["method"].is_string() {
                return Err(Error::Protocol);
            }
            self.buffer(message, bytes)?;
        }
        Ok(())
    }

    pub(super) fn queued(&self) -> impl Iterator<Item = &Value> {
        self.pending.iter().map(|(message, _)| message)
    }

    pub(super) async fn reply(&mut self, id: Value, result: Value) -> Result<(), Error> {
        timeout(DEADLINE, self.send(json!({"id": id, "result": result}))).await?
    }

    pub(super) async fn next(&mut self) -> Result<Value, Error> {
        if let Some((message, bytes)) = self.pending.pop_front() {
            self.buffered_bytes -= bytes;
            return Ok(message);
        }
        let (message, _) = self.read().await?;
        Ok(message)
    }

    #[cfg(test)]
    fn push(&mut self, message: Value) {
        let bytes = message.to_string().len();
        self.buffered_bytes += bytes;
        self.pending.push_back((message, bytes));
    }

    #[cfg(test)]
    fn extend(&mut self, messages: impl IntoIterator<Item = Value>) {
        for message in messages {
            self.push(message);
        }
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
                buffered_bytes: 0,
            },
            conversation,
            resumed_context: None,
            approvals: Approvals::default(),
            terminal_seen: false,
            rejoined: false,
            streamed_items: HashSet::new(),
            line_item: None,
            checked: None,
        };
        Ok((client, peer))
    }

    #[tokio::test]
    async fn a_recovered_turn_cannot_obtain_another_project_grant() -> Result<(), Error> {
        let (mut client, _peer) = fixture().await?;
        let project = std::env::current_dir()?.canonicalize()?;
        let home = project.parent().unwrap();
        let workspace = home.join("Library/Application Support/Orbe/Assistant");
        let thread = ThreadId::new("thread")?;
        client.conversation = Conversation::new(thread.clone(), workspace.clone());
        client.conversation.begin(&thread, TurnId::new("turn")?)?;
        let socket = home.join("orbe-cli/socket");
        client.approvals = Approvals::reviewed(home, &workspace, &socket, workspace.parent())?;
        client.rpc.push(json!({
            "id":7, "method":"item/permissions/requestApproval",
            "params":{"threadId":"thread","turnId":"turn","itemId":"permission","environmentId":"local",
                "cwd":workspace,"reason":"Fix a second project","permissions":{"fileSystem":{"write":[project]}}}
        }));
        assert!(matches!(
            client.next_event().await?,
            Event::UnsupportedTool(_)
        ));
        Ok(())
    }

    #[tokio::test]
    async fn a_resolution_on_the_socket_preempts_a_command_click() -> Result<(), Error> {
        use futures_util::{FutureExt, SinkExt};
        use tokio_tungstenite::tungstenite::Message;

        let (mut client, peer) = fixture().await?;
        let mut server = WebSocketStream::from_raw_socket(peer, Role::Server, None).await;
        client.rpc.push(request(7));
        assert!(matches!(client.next_event().await?, Event::ApprovalPending));
        let id = client.approvals().first().unwrap().id.clone();
        assert!(client.next_event().now_or_never().is_none());
        // The socket has received the resolution, but the reactor has yet
        // to report readiness when the user releases the button.
        let resolved = json!({"method":"serverRequest/resolved",
            "params":{"threadId":"thread","requestId":7}});
        server.send(Message::text(resolved.to_string())).await?;
        assert!(matches!(
            client.decide(&id, Decision::AcceptOnce).await,
            Err(Error::StaleApproval)
        ));
        assert!(matches!(
            client.next_event().await?,
            Event::ApprovalResolved
        ));
        assert!(matches!(
            server.into_inner().into_std()?.read(&mut [0]),
            Err(error) if error.kind() == ErrorKind::WouldBlock
        ));
        Ok(())
    }

    #[tokio::test]
    async fn stale_controls_and_queued_resolutions_cannot_send() -> Result<(), Error> {
        let (mut client, peer) = fixture().await?;
        let turn = TurnId::new("turn")?;
        client.rpc.extend([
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
        client.rpc.push(json!({"method":"turn/completed","params":{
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
            client.rpc.extend([request(7), foreign.clone(), request(8)]);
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
            client.rpc.extend([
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
        client.rpc.push(request(7));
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
        client.rpc.extend([
            request(8),
            json!({"method":"turn/completed","params":{"threadId":"thread","turn":finished}}),
        ]);
        assert!(matches!(client.next_event().await?, Event::Finished(..)));
        Ok(())
    }

    fn tool(id: u32) -> serde_json::Value {
        json!({"method":"item/tool/call","id":id,"params":{
            "threadId":"thread","turnId":"turn","namespace":null,"tool":"orbe_orca","callId":"call",
            "arguments":{"action":"start","assignment":"Two reviews"}
        }})
    }

    #[tokio::test]
    async fn proposal_is_bound_to_the_exact_call_and_replies_only_once() -> Result<(), Error> {
        use futures_util::StreamExt;
        use orbe_core::delegation::CallId;

        let (mut client, peer) = fixture().await?;
        let mut server = WebSocketStream::from_raw_socket(peer, Role::Server, None).await;
        client.rpc.extend([tool(1), tool(1)]);
        assert!(matches!(client.next_event().await?, Event::ApprovalPending));
        let id = client.approvals().first().unwrap().id.clone();
        let proposal = client.orca_call(&id)?.clone();
        assert_eq!(proposal.assignment, "Two reviews");
        assert!(client.decide(&id, Decision::AcceptOnce).await.is_err());
        assert!(client.reject_tool(&id).await.is_err());
        assert!(
            client
                .reply_orca(&id, &CallId::new("other")?, true, "wrong")
                .await
                .is_err()
        );
        client
            .reply_orca(&id, &proposal.call, true, "Receipt saved")
            .await?;
        let message = server.next().await.unwrap()?;
        let response: serde_json::Value = serde_json::from_str(message.to_text()?).unwrap();
        assert_eq!(
            response,
            json!({"id":1,"result":{"success":true,
            "contentItems":[{"type":"inputText","text":"Receipt saved"}]}})
        );
        assert!(
            client
                .reply_orca(&id, &proposal.call, true, "duplicate")
                .await
                .is_err()
        );

        let (mut resumed, _peer) = fixture().await?;
        resumed.rpc.push(tool(2));
        assert!(matches!(
            resumed.next_event().await?,
            Event::ApprovalPending
        ));
        let new_id = &resumed.approvals().first().unwrap().id;
        assert!(resumed.orca_call(&id).is_err());
        assert_eq!(resumed.orca_call(new_id)?.call, proposal.call);
        Ok(())
    }

    #[tokio::test]
    async fn unsupported_tool_allows_only_a_fixed_failure() -> Result<(), Error> {
        use futures_util::StreamExt;
        let (mut client, peer) = fixture().await?;
        let mut server = WebSocketStream::from_raw_socket(peer, Role::Server, None).await;
        let mut foreign = tool(1);
        foreign["params"]["threadId"] = json!("foreign");
        let mut malformed = tool(2);
        malformed["params"]["namespace"] = json!("not-local");
        client.rpc.extend([foreign, malformed]);
        let Event::UnsupportedTool(id) = client.next_event().await? else {
            return Err(Error::Protocol);
        };
        assert!(client.orca_call(&id).is_err());
        assert!(client.decide(&id, Decision::AcceptOnce).await.is_err());
        client.reject_tool(&id).await?;
        let message = server.next().await.unwrap()?;
        let reply: serde_json::Value = serde_json::from_str(message.to_text()?).unwrap();
        assert_eq!(reply["id"], 2);
        assert_eq!(reply["result"]["success"], false);
        assert!(!message.to_text()?.contains("Two reviews"));
        assert!(client.approvals().is_empty());
        Ok(())
    }

    #[tokio::test]
    async fn competing_callbacks_for_one_call_block_execution() -> Result<(), Error> {
        let (mut client, _peer) = fixture().await?;
        client.rpc.extend([tool(1), tool(2)]);
        assert!(matches!(client.next_event().await?, Event::ApprovalPending));
        let id = &client.approvals().first().unwrap().id;
        assert!(matches!(client.orca_call(id), Err(Error::StaleApproval)));
        assert!(matches!(client.next_event().await, Err(Error::Protocol)));
        assert!(client.approvals().is_empty());
        Ok(())
    }
    #[tokio::test]
    async fn buffered_invalidations_block_both_the_next_action_and_the_reply() -> Result<(), Error>
    {
        use futures_util::SinkExt;
        use tokio_tungstenite::tungstenite::Message;

        let mut changed = tool(7);
        changed["params"]["arguments"]["assignment"] = json!("Other work");
        for invalidation in [
            json!({"method":"serverRequest/resolved","params":{"threadId":"thread","requestId":7}}),
            json!({"method":"turn/completed","params":{"threadId":"thread","turn":{"id":"turn","status":"interrupted"}}}),
            changed,
            tool(8),
        ] {
            let (mut client, peer) = fixture().await?;
            let mut server = WebSocketStream::from_raw_socket(peer, Role::Server, None).await;
            client.rpc.push(tool(7));
            assert!(matches!(client.next_event().await?, Event::ApprovalPending));
            let id = client.approvals().first().unwrap().id.clone();
            let call = client.orca_call(&id)?.call.clone();
            client.check_orca(&id, &call).await?;
            for frame in [
                json!({"method":"item/agentMessage/delta","params":{"threadId":"thread",
                    "turnId":"turn","itemId":"i","delta":"preserved"}}),
                invalidation,
            ] {
                server.send(Message::text(frame.to_string())).await?;
            }
            assert!(client.check_orca(&id, &call).await.is_err());
            assert!(!client.has_current_approval());
            assert!(client.reply_orca(&id, &call, true, "stale").await.is_err());
            assert!(matches!(client.next_event().await?, Event::Text(text) if text == "preserved"));
            assert!(matches!(
                server.into_inner().into_std()?.read(&mut [0]),
                Err(error) if error.kind() == ErrorKind::WouldBlock
            ));
        }
        Ok(())
    }

    #[tokio::test]
    async fn finishing_a_tool_rechecks_the_socket_and_preserves_distinct_ids() -> Result<(), Error>
    {
        use futures_util::SinkExt;
        use tokio_tungstenite::tungstenite::Message;

        let (mut client, peer) = fixture().await?;
        let mut server = WebSocketStream::from_raw_socket(peer, Role::Server, None).await;
        client.rpc.push(tool(7));
        assert!(matches!(client.next_event().await?, Event::ApprovalPending));
        let id = client.approvals().first().unwrap().id.clone();
        let call = client.orca_call(&id)?.call.clone();
        let resolve = |request| {
            Message::text(json!({
            "method":"serverRequest/resolved","params":{"threadId":"thread","requestId":request}
        }).to_string())
        };
        server.send(resolve(json!("7"))).await?;
        client.check_orca(&id, &call).await?;
        assert!(client.has_current_approval());
        server.send(resolve(json!(7))).await?;
        assert!(matches!(
            client.reply_orca(&id, &call, true, "stale").await,
            Err(Error::StaleApproval)
        ));
        assert!(matches!(
            client.next_event().await?,
            Event::ApprovalResolved
        ));
        Ok(())
    }

    #[tokio::test]
    async fn only_errors_raised_before_a_turn_starts_prove_a_refusal() -> Result<(), Error> {
        use futures_util::SinkExt;
        use orbe_core::{Runtime, storage::RequestId};
        use tokio_tungstenite::tungstenite::Message;

        for (code, refused) in [
            (json!(-32001), true),
            (json!(-32600), true),
            (json!(-32602), true),
            (json!(-32603), false),
            (json!("-32600"), false),
            (json!(null), false),
        ] {
            let (mut client, peer) = fixture().await?;
            client.finish(&ThreadId::new("thread")?, &TurnId::new("turn")?)?;
            let mut server = WebSocketStream::from_raw_socket(peer, Role::Server, None).await;
            let reply = json!({"id":1,"error":{"code":code,"message":"private details"}});
            server.send(Message::text(reply.to_string())).await?;
            let error = client
                .start_turn("Work", &RequestId::new("request")?)
                .await
                .unwrap_err();
            assert_eq!(Client::refused(&error), refused, "{code}");
            assert!(!error.to_string().contains("private"));
        }
        for error in [
            Error::Rejected("turn/steer", Some(-32600)),
            Error::Timeout,
            Error::Disconnected,
        ] {
            assert!(!Client::refused(&error));
        }
        Ok(())
    }

    #[tokio::test]
    async fn buffered_bytes_tracks_live_backlog_across_partial_drains() -> Result<(), Error> {
        let (mut client, _peer) = fixture().await?;
        client
            .rpc
            .buffer(json!({"method": "m0"}), 3 * 1024 * 1024)?;
        for index in 1..10 {
            client
                .rpc
                .buffer(json!({"method": format!("m{index}")}), 3 * 1024 * 1024)?;
            let _ = client.rpc.next().await?;
            assert_eq!(client.rpc.buffered_bytes, 3 * 1024 * 1024);
        }
        assert!(matches!(
            client.rpc.buffer(json!({"method": "big"}), 6 * 1024 * 1024),
            Err(Error::Overflow)
        ));
        let _ = client.rpc.next().await?;
        assert_eq!(client.rpc.buffered_bytes, 0);
        Ok(())
    }

    #[tokio::test]
    async fn resolved_approval_ids_evict_fifo_while_open_floods_still_overflow() -> Result<(), Error>
    {
        let (mut client, _peer) = fixture().await?;
        for id in 0..1100 {
            assert!(!client.approvals.resolve(&json!(id))?);
        }
        assert!(client.approvals.resolve(&json!(1100)).is_ok());

        let (mut flooded, _peer) = fixture().await?;
        let turn = TurnId::new("turn")?;
        for id in 0..1024_u32 {
            assert!(
                flooded
                    .approvals
                    .register(&request(id), &turn, std::path::Path::new("/project"))?
                    .is_some()
            );
        }
        assert!(matches!(
            flooded
                .approvals
                .register(&request(1024), &turn, std::path::Path::new("/project")),
            Err(Error::Overflow)
        ));
        Ok(())
    }

    #[tokio::test]
    async fn recover_with_observing_active_turn_does_not_fail_on_older_match() -> Result<(), Error>
    {
        use futures_util::SinkExt;
        use orbe_core::storage::{PendingRequest, RequestId};
        use tokio_tungstenite::tungstenite::Message;

        let (mut client, peer) = fixture().await?;
        let mut server = WebSocketStream::from_raw_socket(peer, Role::Server, None).await;
        let reply = json!({"id": 1, "result": {
            "data": [
                {"id": "turn", "status": "inProgress", "itemsView": "full", "items": []},
                {"id": "older", "status": "completed", "itemsView": "full", "items": [
                    {"type": "userMessage", "clientId": "intent"},
                    {"type": "agentMessage", "text": "Done."}
                ]}
            ],
            "nextCursor": null
        }});
        server.send(Message::text(reply.to_string())).await?;
        let pending = PendingRequest {
            id: RequestId::new("intent")?,
            turn: None,
        };
        let found = client.recover(&pending, None).await?.unwrap();
        assert_eq!(found.id.as_str(), "older");
        assert_eq!(
            client.conversation.active_turn().map(TurnId::as_str),
            Some("turn")
        );
        Ok(())
    }
}
