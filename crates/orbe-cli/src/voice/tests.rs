use super::*;
use crate::{Options, input::Lines, interact};
use futures_util::{SinkExt, StreamExt};
use orbe_core::delegation::{CallId, DelegationStore, Target};
use orbe_core::storage::Storage;
use orbe_core::{Conversation, ThreadId};
use orbe_storage::SqliteStore;
use serde_json::{Value, json};
use std::path::Path;
use std::time::Duration;
use tokio::net::{UnixListener, UnixStream};
use tokio::time::timeout;
use tokio_tungstenite::{WebSocketStream, accept_async, tungstenite::Message};

pub(crate) struct Server(WebSocketStream<UnixStream>);

impl Server {
    pub(crate) async fn frame(&mut self) -> Result<Value> {
        let message = self.0.next().await.ok_or("socket closed")??;
        let frame: Value = serde_json::from_str(message.to_text()?)?;
        Ok(frame)
    }

    async fn receive(&mut self, method: &str) -> Result<Value> {
        let frame = self.frame().await?;
        assert_eq!(frame["method"], method);
        Ok(frame)
    }

    pub(crate) async fn send(&mut self, message: Value) -> Result<()> {
        self.0.send(Message::text(message.to_string())).await?;
        Ok(())
    }

    pub(crate) async fn reply(&mut self, method: &str, result: Value) -> Result<()> {
        let request = self.receive(method).await?;
        self.send(json!({"id":request["id"], "result":result}))
            .await
    }

    pub(crate) async fn open(listener: &UnixListener, cwd: &Path, resume: bool) -> Result<Self> {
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
        self.answer("first", "Le test passe.\nPrivate details.")
            .await
    }

    async fn answer(&mut self, turn: &str, text: &str) -> Result<()> {
        self.reply(
            "thread/turns/list",
            json!({"data":[
            {"id":turn, "status":"completed", "itemsView":"full", "items":[
                {"type":"commandExecution","text":"private output"},
                {"type":"agentMessage","text":text}
            ]}
        ],"nextCursor":null}),
        )
        .await
    }

    async fn result(&mut self, port: &Port, turn: &str, text: &str) -> Result<String> {
        let mut replies = port.submit(Intent::Result, "Quels résultats ?".into());
        self.answer(turn, text).await?;
        let answer = replies.recv().await.ok_or("missing reply")?;
        assert_eq!(replies.recv().await, None);
        Ok(answer)
    }
}

#[tokio::test]
async fn a_lost_assignment_receipt_survives_restart_without_hiding_a_later_answer() -> Result<()> {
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
    let store = SqliteStore::open(&directory).await?;
    let conversation = Conversation::new(ThreadId::new("session")?, cwd.clone());
    let (session, request) = store.record_intent(&conversation).await?;
    let turn = TurnId::new("first")?;
    store.acknowledge(&session, &request, &turn).await?;
    let call = CallId::new("private-call")?;
    store
        .begin_delegation(&session, &request, &turn, &call, Target::New)
        .await?;
    store.finish_displayed(&session, &request, &turn).await?;

    let port = Port::default();
    let (input, lines) = mpsc::channel(1);
    let (switch, mut enabled) = watch::channel(false);
    let verify = async {
        let mut server = Server::open(&listener, &cwd, true).await?;
        enabled.changed().await?;
        let state = inspect(&port, Intent::Status, "Quel état ?").await?;
        assert!(state.starts_with("Codex is idle.") && state.contains("unconfirmed"));
        let unrelated = server
            .result(&port, "different", "Both workers finished.")
            .await?;
        assert!(unrelated.contains("No matching"));
        let result = server
            .result(&port, "first", "Both workers finished.")
            .await?;
        assert!(result.contains("unconfirmed") && result.contains("unverified"));
        assert!(!result.contains("finished") && !result.contains("private-call"));

        // Only this explicit new press starts another turn.
        let mut reply = port.submit(Intent::Ask, "Explique le test".into());
        let start = server.receive("turn/start").await?;
        assert_eq!(start["params"]["input"][0]["text"], "Explique le test");
        server
            .send(json!({"id":start["id"],"result":{"turn":{"id":"second"}}}))
            .await?;
        assert!(reply.recv().await.is_some());
        server
            .send(json!({"method":"item/agentMessage/delta",
            "params":{"threadId":"session","turnId":"second","itemId":"i","delta":"progress"}}))
            .await?;
        server
            .send(
                json!({"method":"turn/completed","params":{"threadId":"session",
            "turn":{"id":"second","status":"completed"}}}),
            )
            .await?;
        server
            .answer("second", "Le test vérifie les limites.")
            .await?;
        assert_eq!(
            reply.recv().await.as_deref(),
            Some("Le test vérifie les limites.")
        );
        assert_eq!(
            server
                .result(&port, "second", "Le test vérifie les limites.")
                .await?,
            "Le test vérifie les limites."
        );
        input.send("/detach".into()).await?;
        assert!(!matches!(server.0.next().await, Some(Ok(Message::Text(_)))));
        Result::Ok(())
    };
    timeout(Duration::from_secs(5), async {
        tokio::try_join!(
            interact(
                &options,
                &cwd,
                &directory,
                Lines::new(Some(lines)).0,
                switch,
                &port
            ),
            verify
        )
    })
    .await??;
    let saved = store
        .latest_delegation(&session)
        .await?
        .ok_or("lost assignment")?;
    assert_eq!(saved.call, call);
    assert!(saved.receipt.is_none());
    Ok(())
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
                assert!(
                    rejected.contains("Voice cannot run controls") && !rejected.contains("capsule")
                );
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
            tokio::try_join!(biased; interact(&options, &cwd, &directory, Lines::new(Some(lines)).0, switch, &port), verify)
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
        let notice = replies.recv().await.ok_or("no approval notice")?;
        assert_eq!(notice, APPROVAL);
        assert!(notice.contains("capsule") && !notice.contains("private command"));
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
            assert!(reply.contains("capsule"));
        }
        let busy = inspect(&port, Intent::Ask, "Oui, fais un autre test").await?;
        assert!(busy.starts_with(APPROVAL));
        input.send("/detach".into()).await?;
        assert!(!matches!(server.0.next().await, Some(Ok(Message::Text(_)))));
        Result::Ok(())
    };
    timeout(Duration::from_secs(5), async {
        tokio::try_join!(
            interact(
                &options,
                &cwd,
                &directory,
                Lines::new(Some(lines)).0,
                switch,
                &port
            ),
            verify
        )
    })
    .await??;
    Ok(())
}
