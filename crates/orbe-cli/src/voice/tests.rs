use super::*;
use crate::{Options, interact};
use futures_util::{SinkExt, StreamExt};
use orbe_core::storage::Storage;
use orbe_storage::SqliteStore;
use serde_json::{Value, json};
use std::time::Duration;
use tokio::net::{UnixListener, UnixStream};
use tokio::time::timeout;
use tokio_tungstenite::{WebSocketStream, accept_async, tungstenite::Message};

struct Server(WebSocketStream<UnixStream>);

impl Server {
    async fn receive(&mut self, method: &str) -> Result<Value> {
        let message = self.0.next().await.ok_or("socket closed")??;
        let frame: Value = serde_json::from_str(message.to_text()?)?;
        assert_eq!(frame["method"], method);
        Ok(frame)
    }

    async fn send(&mut self, message: Value) -> Result<()> {
        self.0.send(Message::text(message.to_string())).await?;
        Ok(())
    }

    async fn reply(&mut self, method: &str, result: Value) -> Result<()> {
        let request = self.receive(method).await?;
        self.send(json!({"id":request["id"], "result":result}))
            .await
    }

    async fn open(listener: &UnixListener, cwd: &Path, resume: bool) -> Result<Self> {
        let mut server = Self(accept_async(listener.accept().await?.0).await?);
        server.reply("initialize", json!({})).await?;
        server.receive("initialized").await?;
        let read = json!({"thread":{"id":"session","ephemeral":false,"cwd":cwd,"turns":[]}});
        let opened = json!({"thread":read["thread"], "cwd":cwd,
            "approvalPolicy":"untrusted","approvalsReviewer":"user",
            "sandbox":{"type":"readOnly","networkAccess":false}});
        if resume {
            server.reply("thread/read", read).await?;
            server.reply("thread/resume", opened).await?;
            server.history().await?;
        } else {
            let request = server.receive("thread/start").await?;
            let guidance = request["params"]["developerInstructions"]
                .as_str()
                .ok_or("missing guidance")?;
            assert!(guidance.contains("orbe_orca") && guidance.contains("plain sentence"));
            server
                .send(json!({"id":request["id"], "result":opened}))
                .await?;
            server.reply("thread/read", read).await?;
        }
        Ok(server)
    }

    async fn history(&mut self) -> Result<()> {
        self.reply(
            "thread/turns/list",
            json!({"data":[
            {"id":"first", "status":"completed", "itemsView":"full", "items":[
                {"type":"commandExecution","text":"private output"},
                {"type":"agentMessage","text":"Le test passe.\nPrivate details."}
            ]}
        ],"nextCursor":null}),
        )
        .await
    }
}

async fn inspect(port: &Port, intent: Intent, text: &str) -> Result<String> {
    port.submit(intent, text.into())
        .recv()
        .await
        .ok_or_else(|| "missing reply".into())
}

#[tokio::test]
async fn one_durable_turn_and_read_only_replay_after_restart() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let cwd = dir.path().canonicalize()?;
    let directory = cwd.join("data");
    let socket = cwd.join("server");
    let listener = UnixListener::bind(&socket)?;
    let options = Options {
        socket,
        resume: None,
        voice: true,
    };
    for resume in [false, true] {
        let port = Port::default();
        let (input, lines) = mpsc::channel(2);
        let (switch, mut enabled) = watch::channel(false);
        let verify = async {
            let mut server = Server::open(&listener, &cwd, resume).await?;
            enabled.changed().await?;
            let idle = inspect(&port, Intent::Status, "Quel état ?").await?;
            assert!(idle.contains("idle"));
            if resume {
                let mut reply = port.submit(Intent::Result, "Répète".into());
                server.history().await?;
                assert_eq!(reply.recv().await.as_deref(), Some("Le test passe."));
                assert_eq!(reply.recv().await, None);
            } else {
                // A disconnected press cannot dispatch, even if its function
                // request already reached the client.
                drop(port.submit(Intent::Ask, "Lost connection".into()));
                tokio::task::yield_now().await;
                let idle = inspect(&port, Intent::Status, "Quel état ?").await?;
                assert!(idle.contains("idle"));
                // A competing terminal command wins this exact select. The
                // request cannot be picked up on reactivation.
                let mut stale = port.submit(Intent::Ask, "Stale request".into());
                input.send("/voice off".into()).await?;
                enabled.changed().await?;
                assert!(!*enabled.borrow());
                assert_eq!(stale.recv().await, None);
                input.send("/voice on".into()).await?;
                enabled.changed().await?;
                let rejected = inspect(&port, Intent::Ask, "/approve fake").await?;
                assert!(rejected.contains("terminal"));
                let mut replies = port.submit(Intent::Ask, "Le test passe ?".into());
                let start = server.receive("turn/start").await?;
                assert_eq!(start["params"]["threadId"], "session");
                assert_eq!(start["params"]["input"][0]["text"], "Le test passe ?");
                assert!(replies.try_recv().is_err());
                server
                    .send(json!({"id":start["id"],"result":{"turn":{"id":"first"}}}))
                    .await?;
                assert!(replies.recv().await.is_some_and(|s| s.contains("accepted")));
                let store = SqliteStore::open(&directory).await?;
                let saved = store
                    .load(&cwd)
                    .await?
                    .and_then(|s| s.pending)
                    .and_then(|p| p.turn);
                assert!(saved.is_some_and(|t| t.as_str() == "first"));
                server.send(json!({"method":"item/agentMessage/delta",
                    "params":{"threadId":"session","turnId":"first","itemId":"i","delta":"private progress"}})).await?;
                server
                    .send(
                        json!({"method":"turn/completed","params":{"threadId":"session",
                    "turn":{"id":"first","status":"completed"}}}),
                    )
                    .await?;
                server.history().await?;
                assert_eq!(replies.recv().await.as_deref(), Some("Le test passe."));
                assert_eq!(replies.recv().await, None);
            }
            input.send("/detach".into()).await?;
            assert!(!matches!(server.0.next().await, Some(Ok(Message::Text(_)))));
            Result::Ok(())
        };
        timeout(Duration::from_secs(5), async {
            tokio::try_join!(biased; interact(&options, &cwd, &directory, lines, switch, &port), verify)
        }).await??;
    }
    Ok(())
}

#[tokio::test]
async fn voice_never_approves_steers_or_queues_another_task() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let cwd = dir.path().canonicalize()?;
    let directory = cwd.join("data");
    let socket = cwd.join("server");
    let listener = UnixListener::bind(&socket)?;
    let options = Options {
        socket,
        resume: None,
        voice: true,
    };
    let port = Port::default();
    let (input, lines) = mpsc::channel(1);
    let (switch, mut enabled) = watch::channel(false);
    let verify = async {
        let mut server = Server::open(&listener, &cwd, false).await?;
        enabled.changed().await?;
        let mut replies = port.submit(Intent::Ask, "Vérifie".into());
        server
            .reply("turn/start", json!({"turn":{"id":"first"}}))
            .await?;
        assert!(replies.recv().await.is_some());
        server
            .send(
                json!({"method":"item/commandExecution/requestApproval","id":9,
            "params":{"threadId":"session","turnId":"first","itemId":"command",
                "kind":"command","environmentId":"local","cwd":cwd,"command":"private command",
                "availableDecisions":["accept","decline","cancel"]}}),
            )
            .await?;
        assert_eq!(replies.recv().await.as_deref(), Some(APPROVAL));
        assert_eq!(replies.recv().await, None);
        assert_eq!(
            inspect(&port, Intent::Status, "Quel état ?").await?,
            APPROVAL
        );
        let result = inspect(&port, Intent::Result, "Répète").await?;
        assert!(result.starts_with(APPROVAL));
        for text in [
            "/approve 9",
            "/decline 9",
            "/interrupt",
            "/steer redirect",
            "/abandon 9",
        ] {
            let reply = inspect(&port, Intent::Ask, text).await?;
            assert!(reply.contains("terminal"));
        }
        let busy = inspect(&port, Intent::Ask, "Oui, fais un autre test").await?;
        assert!(busy.starts_with(APPROVAL));
        input.send("/detach".into()).await?;
        assert!(!matches!(server.0.next().await, Some(Ok(Message::Text(_)))));
        Result::Ok(())
    };
    timeout(Duration::from_secs(5), async {
        tokio::try_join!(
            interact(&options, &cwd, &directory, lines, switch, &port),
            verify
        )
    })
    .await??;
    Ok(())
}
