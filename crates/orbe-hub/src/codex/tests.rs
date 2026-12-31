use std::sync::Arc;

use futures_util::{SinkExt, StreamExt};
use serde_json::{Value, json};
use tempfile::TempDir;
use tokio::net::{UnixListener, UnixStream};
use tokio::sync::Notify;
use tokio::time::timeout;
use tokio_tungstenite::{WebSocketStream, accept_async, tungstenite::Message};

use super::*;
use crate::Decision;
use crate::link::{Handle, link};

struct Server {
    socket: WebSocketStream<UnixStream>,
    project: PathBuf,
}

impl Server {
    async fn accept(listener: &UnixListener, project: &Path) -> Self {
        Self::sign_in(listener, project, "chatgpt", true).await
    }

    async fn sign_in(listener: &UnixListener, project: &Path, account: &str, openai: bool) -> Self {
        let (stream, _) = listener.accept().await.unwrap();
        let mut server = Self {
            socket: accept_async(stream).await.unwrap(),
            project: project.to_owned(),
        };
        server.answer("initialize", json!({})).await;
        assert_eq!(server.receive().await["method"], "initialized");
        let account = json!({"account":{"type":account}, "requiresOpenaiAuth":openai});
        server.answer("account/read", account).await;
        server
    }

    async fn receive(&mut self) -> Value {
        let message = timeout(Duration::from_secs(5), self.socket.next()).await;
        let message = message.unwrap().unwrap().unwrap();
        serde_json::from_str(message.to_text().unwrap()).unwrap()
    }

    async fn send(&mut self, message: Value) {
        let message = Message::text(message.to_string());
        self.socket.send(message).await.unwrap();
    }

    async fn answer(&mut self, method: &str, result: Value) -> Value {
        let request = self.receive().await;
        assert_eq!(request["method"], method, "{request}");
        self.send(json!({"id":request["id"], "result":result}))
            .await;
        request["params"].clone()
    }

    async fn notify(&mut self, method: &str, mut params: Value) {
        params["threadId"] = "thread".into();
        params["turnId"] = "turn".into();
        self.send(json!({"method":method, "params":params})).await;
    }

    fn thread(&self) -> Value {
        json!({"id":"thread", "ephemeral":false, "cwd":self.project, "turns":[]})
    }

    fn opened(&self) -> Value {
        json!({"thread":self.thread(), "cwd":self.project, "approvalPolicy":"on-request",
            "approvalsReviewer":"user", "sandbox":{"type":"readOnly", "networkAccess":false}})
    }

    async fn start(&mut self) -> Value {
        let opened = self.answer("thread/start", self.opened()).await;
        let thread = json!({"thread":self.thread()});
        self.answer("thread/read", thread).await;
        opened
    }

    async fn turn(&mut self) -> Value {
        self.answer("turn/start", json!({"turn":{"id":"turn"}}))
            .await
    }

    async fn finish(&mut self, status: &str) {
        let turn = json!({"turn":{"id":"turn", "status":status}});
        self.notify("turn/completed", turn).await;
    }

    async fn history(&mut self, id: &str, text: &str) {
        let page = json!({"nextCursor":null, "data":[{"id":id, "status":"completed",
            "itemsView":"full", "items":[{"type":"agentMessage", "text":text}]}]});
        self.answer("thread/turns/list", page).await;
    }
}

struct Fixture {
    dir: TempDir,
    project: PathBuf,
    listener: UnixListener,
}

impl Fixture {
    fn new() -> Self {
        let dir = tempfile::tempdir_in("/tmp").unwrap();
        let project = dir.path().join("project");
        std::fs::create_dir(&project).unwrap();
        let project = project.canonicalize().unwrap();
        std::fs::create_dir(dir.path().join("server")).unwrap();
        let listener = UnixListener::bind(dir.path().join("server/socket")).unwrap();
        Self {
            dir,
            project,
            listener,
        }
    }

    async fn turn(&self, thread: &mut Option<ThreadId>, link: &mut Link) -> Result<State, Error> {
        let home = self.dir.path().canonicalize().unwrap();
        let id = RequestId::new("orbe-task-1-1").unwrap();
        let socket = self.dir.path().join("server/socket");
        turn(&socket, &self.project, &home, "Corrige", &id, thread, link).await
    }
}

fn wire() -> (Link, Handle, Arc<Notify>) {
    let changed = Arc::new(Notify::new());
    let (link, handle) = link(Arc::clone(&changed));
    (link, handle, changed)
}

#[tokio::test]
async fn a_write_waits_for_the_user_and_the_answer_comes_from_history() {
    let fixture = Fixture::new();
    let (mut link, handle, changed) = wire();
    let service = async {
        let mut server = Server::accept(&fixture.listener, &fixture.project).await;
        let opened = server.start().await;
        assert_eq!(opened["sandbox"], "read-only");
        assert_eq!(opened["dynamicTools"], json!([]));
        assert_eq!(server.turn().await["input"][0]["text"], "Corrige");
        let delta = json!({"itemId":"a", "delta":"Je lis.\nJe corrige."});
        server.notify("item/agentMessage/delta", delta).await;
        server
            .send(
                json!({"id":9, "method":"item/permissions/requestApproval", "params":{
                "threadId":"thread", "turnId":"turn", "itemId":"p", "environmentId":"local",
                "cwd":fixture.project, "reason":"Corriger le test",
                "permissions":{"fileSystem":{"write":[fixture.project]}}}}),
            )
            .await;
        let reply = server.receive().await;
        assert_eq!(reply["id"], 9);
        assert_eq!(
            reply["result"]["permissions"]["fileSystem"]["write"],
            json!([fixture.project])
        );
        server.finish("completed").await;
        server.history("turn", "C'est corrigé.\nDétails").await;
    };
    let user = async {
        while handle.approval.borrow().is_none() {
            changed.notified().await;
        }
        let shown = handle.approval.borrow().clone().unwrap();
        assert_eq!(shown.project_write().unwrap().0, fixture.project);
        assert_eq!(handle.progress.borrow().as_deref(), Some("Je corrige."));
        let order = Order::Decide(shown.id, Decision::AcceptOnce);
        handle.orders.send(order).unwrap();
    };
    let mut thread = None;
    let (state, (), ()) = tokio::join!(fixture.turn(&mut thread, &mut link), service, user);
    assert_eq!(
        state.unwrap(),
        State::Done("C'est corrigé.\nDétails".into())
    );
    assert_eq!(thread, Some(ThreadId::new("thread").unwrap()));
    assert!(handle.approval.borrow().is_none());
}

#[tokio::test]
async fn a_follow_up_resumes_the_same_thread_and_can_be_redirected_then_stopped() {
    let fixture = Fixture::new();
    let (mut link, handle, _) = wire();
    let service = async {
        let mut server = Server::accept(&fixture.listener, &fixture.project).await;
        let read = json!({"thread":server.thread()});
        server.answer("thread/read", read).await;
        let opened = server.opened();
        let resumed = server.answer("thread/resume", opened).await;
        assert_eq!(resumed["threadId"], "thread");
        assert_eq!(resumed["sandbox"], "read-only");
        server.history("earlier", "Avant").await;
        server.turn().await;
        let order = Order::Steer("Seulement les tests".into());
        handle.orders.send(order).unwrap();
        let steered = server.answer("turn/steer", json!({"turnId":"turn"})).await;
        assert_eq!(steered["input"][0]["text"], "Seulement les tests");
        handle.orders.send(Order::Stop).unwrap();
        server.answer("turn/interrupt", json!({})).await;
        server.finish("interrupted").await;
    };
    let mut thread = Some(ThreadId::new("thread").unwrap());
    let (state, ()) = tokio::join!(fixture.turn(&mut thread, &mut link), service);
    assert_eq!(state.unwrap(), State::Stopped);
    assert!(thread.is_some());
}

#[tokio::test]
async fn only_a_chatgpt_subscription_can_open_a_thread() {
    for (account, openai) in [
        ("apiKey", true),
        ("amazonBedrock", true),
        ("chatgpt", false),
    ] {
        let fixture = Fixture::new();
        let (mut link, _handle, _) = wire();
        let mut thread = None;
        let (state, _server) = tokio::join!(
            fixture.turn(&mut thread, &mut link),
            Server::sign_in(&fixture.listener, &fixture.project, account, openai)
        );
        assert!(matches!(state, Err(Error::Codex(CodexError::Billed))));
        assert_eq!(thread, None);
    }
}

#[tokio::test]
async fn a_stop_that_arrives_first_prevents_the_turn() {
    let fixture = Fixture::new();
    let (mut link, handle, _) = wire();
    handle.orders.send(Order::Stop).unwrap();
    let service = async {
        let mut server = Server::accept(&fixture.listener, &fixture.project).await;
        server.start().await;
        server.socket.next().await
    };
    let mut thread = None;
    let (state, next) = tokio::join!(fixture.turn(&mut thread, &mut link), service);
    assert_eq!(state.unwrap(), State::Stopped);
    assert!(!matches!(next, Some(Ok(Message::Text(_)))));
}

#[tokio::test]
async fn a_correction_codex_did_not_confirm_is_reported_and_nothing_restarts() {
    let refused = json!({"error":{"code":-32600, "message":"no active turn"}});
    let unclear = json!({"result":{"turnId":"other"}});
    let taken = json!({"result":{"turnId":"turn"}});
    for (reply, stop, missed) in [
        (&refused, false, true),
        (&unclear, false, true),
        (&refused, true, true),
        (&taken, false, false),
    ] {
        let fixture = Fixture::new();
        let (mut link, handle, _) = wire();
        let service = async {
            let mut server = Server::accept(&fixture.listener, &fixture.project).await;
            server.start().await;
            server.turn().await;
            let order = Order::Steer("Seulement les tests".into());
            handle.orders.send(order).unwrap();
            let steer = server.receive().await;
            assert_eq!(steer["method"], "turn/steer");
            let mut reply = reply.clone();
            reply["id"] = steer["id"].clone();
            server.send(reply).await;
            if stop {
                handle.orders.send(Order::Stop).unwrap();
                server.answer("turn/interrupt", json!({})).await;
            }
            // The turn can still win the race against a stop.
            server.finish("completed").await;
            server.history("turn", "Fini.").await;
            server
        };
        let mut thread = None;
        let (state, mut server) = tokio::join!(fixture.turn(&mut thread, &mut link), service);
        assert_eq!(state.unwrap(), State::Done("Fini.".into()));
        assert_eq!(link.close(), missed);
        assert!(handle.orders.send(Order::Stop).is_err());
        assert!(!matches!(
            server.socket.next().await,
            Some(Ok(Message::Text(_)))
        ));
    }
}

#[tokio::test]
async fn a_later_accepted_correction_does_not_hide_a_missed_one() {
    let fixture = Fixture::new();
    let (mut link, handle, _) = wire();
    let service = async {
        let mut server = Server::accept(&fixture.listener, &fixture.project).await;
        server.start().await;
        server.turn().await;
        for text in ["Seulement les tests", "Et le README"] {
            handle.orders.send(Order::Steer(text.into())).unwrap();
        }
        let steer = server.receive().await;
        let error = json!({"code":-32600, "message":"not now"});
        server.send(json!({"id":steer["id"], "error":error})).await;
        server.answer("turn/steer", json!({"turnId":"turn"})).await;
        server.finish("completed").await;
        server.history("turn", "Fini.").await;
    };
    let mut thread = None;
    let (state, ()) = tokio::join!(fixture.turn(&mut thread, &mut link), service);
    assert!(state.is_ok());
    assert!(link.close());
}

#[tokio::test]
async fn progress_stays_small_however_long_the_answer_is() {
    let fixture = Fixture::new();
    let (mut link, handle, _) = wire();
    let service = async {
        let mut server = Server::accept(&fixture.listener, &fixture.project).await;
        server.start().await;
        server.turn().await;
        let delta = json!({"itemId":"a", "delta":"é".repeat(PROGRESS)});
        server.notify("item/agentMessage/delta", delta).await;
        server.finish("completed").await;
        server.history("turn", "Fini.").await;
    };
    let mut thread = None;
    let (state, ()) = tokio::join!(fixture.turn(&mut thread, &mut link), service);
    assert!(state.is_ok());
    assert_eq!(handle.progress.borrow().as_ref().unwrap().len(), PROGRESS);
}

#[tokio::test]
async fn a_server_that_ends_between_tasks_is_cleaned_up_at_once() {
    let dir = tempfile::tempdir_in("/tmp").unwrap();
    let _listener = UnixListener::bind(dir.path().join("target")).unwrap();
    let program = dir.path().join("codex");
    let script = "#!/bin/sh\nln -s \"$PWD/target\" \"${5#unix://}\"\n\
        while [ ! -e finish ]; do sleep 0.01; done\n";
    std::fs::write(&program, script).unwrap();
    let mode = std::os::unix::fs::PermissionsExt::from_mode(0o700);
    std::fs::set_permissions(&program, mode).unwrap();
    let codex = Codex::new(program, dir.path().into(), dir.path().into());
    let first = codex.socket().await.unwrap();
    assert_eq!(codex.socket().await.unwrap(), first);
    std::fs::write(dir.path().join("finish"), []).unwrap();
    let cleaned = async {
        while first.parent().unwrap().exists() {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    };
    timeout(Duration::from_secs(5), cleaned).await.unwrap();
    std::fs::remove_file(dir.path().join("finish")).unwrap();
    let second = codex.socket().await.unwrap();
    assert_ne!(first, second);
    codex.stop().await.unwrap();
    assert!(!second.parent().unwrap().exists());
}
