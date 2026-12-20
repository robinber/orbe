//! Exercise the real Orbe process against an isolated, scripted Unix WebSocket.

#![cfg(test)]
#![forbid(unsafe_code)]

use std::process::{Output, Stdio};
use std::time::Duration;

use futures_util::{SinkExt, StreamExt};
use serde_json::{Value, json};
use tempfile::TempDir;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{UnixListener, UnixStream};
use tokio::process::{Child, Command};
use tokio::time::timeout;
use tokio_tungstenite::{WebSocketStream, accept_async, tungstenite::Message};

type Result<T> = std::result::Result<T, Box<dyn std::error::Error>>;
const WAIT: Duration = Duration::from_secs(5);

struct Fixture {
    _dir: TempDir,
    child: Child,
    socket: WebSocketStream<UnixStream>,
    opened: Value,
}

impl Fixture {
    async fn launch(args: &[&str]) -> Result<Self> {
        let dir = tempfile::tempdir_in("/tmp")?;
        let path = dir.path().join("codex.sock");
        let cwd = dir.path().canonicalize()?;
        let listener = UnixListener::bind(&path)?;
        let child = Command::new(env!("CARGO_BIN_EXE_orbe"))
            .arg("--socket")
            .arg(path)
            .args(args)
            .current_dir(&cwd)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .kill_on_drop(true)
            .spawn()?;
        let (stream, _) = timeout(WAIT, listener.accept()).await??;
        let socket = timeout(WAIT, accept_async(stream)).await??;
        let opened = json!({
            "thread": {"id":"thread-1", "ephemeral":false, "cwd":cwd},
            "cwd":cwd, "approvalPolicy":"untrusted", "approvalsReviewer":"user",
            "sandbox":{"type":"readOnly", "networkAccess":false}
        });
        let mut fixture = Self {
            _dir: dir,
            child,
            socket,
            opened,
        };
        let request = fixture.receive("initialize").await?;
        assert_eq!(request["params"]["clientInfo"]["name"], "orbe");
        fixture.reply(&request, json!({})).await?;
        fixture.receive("initialized").await?;
        Ok(fixture)
    }

    async fn receive(&mut self, method: &str) -> Result<Value> {
        let message = timeout(WAIT, self.socket.next()).await?.ok_or("closed")??;
        let value: Value = serde_json::from_str(message.to_text()?)?;
        assert_eq!(value["method"], method);
        Ok(value)
    }

    async fn send(&mut self, message: Value) -> Result<()> {
        self.socket.send(Message::text(message.to_string())).await?;
        Ok(())
    }

    async fn reply(&mut self, request: &Value, result: Value) -> Result<()> {
        self.send(json!({"id":request["id"], "result":result}))
            .await
    }

    async fn start(&mut self) -> Result<()> {
        let request = self.receive("thread/start").await?;
        let params = &request["params"];
        assert_eq!(params["cwd"], self.opened["cwd"]);
        assert_eq!(params["sandbox"], "read-only");
        assert_eq!(params["approvalPolicy"], "untrusted");
        assert_eq!(params["approvalsReviewer"], "user");
        assert_eq!(params["ephemeral"], false);
        self.reply(&request, self.opened.clone()).await
    }

    async fn resume(&mut self) -> Result<Value> {
        let read = self.receive("thread/read").await?;
        assert_eq!(read["params"]["threadId"], "thread-1");
        self.reply(&read, json!({"thread":self.opened["thread"]}))
            .await?;
        let resume = self.receive("thread/resume").await?;
        assert_eq!(
            resume["params"],
            json!({"threadId":"thread-1","excludeTurns":true})
        );
        self.reply(&resume, self.opened.clone()).await?;
        let request = self.receive("thread/turns/list").await?;
        assert_eq!(
            request["params"],
            json!({
                "threadId":"thread-1","itemsView":"full","sortDirection":"desc","limit":1
            })
        );
        Ok(request)
    }

    async fn input(&mut self, line: &[u8]) -> Result<()> {
        self.child
            .stdin
            .as_mut()
            .ok_or("missing stdin")?
            .write_all(line)
            .await?;
        Ok(())
    }

    async fn finish(mut self) -> Result<Output> {
        let _keep_open = self.child.stdin.take();
        let output = timeout(WAIT, self.child.wait_with_output()).await??;
        // A dropped connection must not answer an approval or interrupt work.
        assert!(!matches!(
            timeout(WAIT, self.socket.next()).await?,
            Some(Ok(Message::Text(_)))
        ));
        Ok(output)
    }
}

fn delta(thread: &str, turn: &str, text: &str) -> Value {
    json!({"method":"item/agentMessage/delta",
           "params":{"threadId":thread,"turnId":turn,"itemId":"i","delta":text}})
}

fn completed() -> Value {
    json!({"method":"turn/completed",
        "params":{"threadId":"thread-1","turn":{"id":"t","status":"completed"}}})
}

#[tokio::test]
async fn streams_before_completion_and_ignores_unrelated_output() -> Result<()> {
    let mut f = Fixture::launch(&[]).await?;
    f.start().await?;
    f.input(b"private prompt\n").await?;
    let request = f.receive("turn/start").await?;
    assert_eq!(request["params"]["threadId"], "thread-1");
    assert_eq!(request["params"]["input"][0]["text"], "private prompt");
    f.send(delta("other", "t", "wrong thread")).await?;
    f.send(delta("thread-1", "past", "wrong turn")).await?;
    f.send(delta("thread-1", "t", "Hello")).await?;
    f.reply(&request, json!({"turn":{"id":"t","status":"inProgress"}}))
        .await?;
    let mut first = [0; 5];
    let stdout = f.child.stdout.as_mut().ok_or("missing stdout")?;
    timeout(WAIT, stdout.read_exact(&mut first)).await??;
    assert_eq!(&first, b"Hello");
    f.send(delta("thread-1", "t", "\u{1b} world")).await?;
    f.send(completed()).await?;
    drop(f.child.stdin.take());
    let output = f.finish().await?;
    assert!(output.status.success());
    assert_eq!(output.stdout, b" world\n");
    let diagnostics = String::from_utf8(output.stderr)?;
    assert!(diagnostics.contains("thread thread-1"));
    assert!(diagnostics.contains("turn t Completed"));
    assert!(!diagnostics.contains("private prompt"));
    Ok(())
}

#[tokio::test]
async fn detach_does_not_cancel_an_active_turn() -> Result<()> {
    let mut f = Fixture::launch(&[]).await?;
    f.start().await?;
    f.input(b"run\n/detach\n").await?;
    let request = f.receive("turn/start").await?;
    f.reply(&request, json!({"turn":{"id":"t","status":"inProgress"}}))
        .await?;
    assert!(f.finish().await?.status.success());
    Ok(())
}

#[tokio::test]
async fn replays_history_without_starting_another_turn() -> Result<()> {
    let mut f = Fixture::launch(&["--resume", "thread-1"]).await?;
    let list = f.resume().await?;
    f.reply(
        &list,
        json!({"data":[{"id":"t","status":"completed","items":[
            {"type":"agentMessage","text":"Earlier"},
            {"type":"agentMessage","text":"Recovered"}
        ]}]}),
    )
    .await?;
    f.input(b"/detach\n").await?;
    let output = f.finish().await?;
    assert!(output.status.success());
    assert_eq!(output.stdout, b"Recovered\n");
    Ok(())
}

#[tokio::test]
async fn replayed_approval_before_history_reply_is_never_auto_answered() -> Result<()> {
    let mut f = Fixture::launch(&["--resume", "thread-1"]).await?;
    let list = f.resume().await?;
    f.send(
        json!({"method":"item/commandExecution/requestApproval","id":list["id"],
        "params":{"threadId":"thread-1","turnId":"t","itemId":"i","command":"private command"}}),
    )
    .await?;
    f.reply(
        &list,
        json!({"data":[{"id":"t","status":"inProgress","items":[]}]}),
    )
    .await?;
    drop(f.child.stdin.take());
    let output = f.finish().await?;
    assert!(output.status.success());
    let diagnostics = String::from_utf8(output.stderr)?;
    assert!(diagnostics.contains("Approval pending"));
    assert!(!diagnostics.contains("private command"));
    Ok(())
}

#[tokio::test]
async fn refuses_workspace_mismatch_before_resume() -> Result<()> {
    let mut f = Fixture::launch(&["--resume", "thread-1"]).await?;
    let read = f.receive("thread/read").await?;
    f.reply(
        &read,
        json!({"thread":{"id":"thread-1","ephemeral":false,"cwd":"/wrong"}}),
    )
    .await?;
    let output = f.finish().await?;
    assert!(!output.status.success());
    assert!(String::from_utf8(output.stderr)?.contains("workspace mismatch"));
    Ok(())
}

#[tokio::test]
async fn refuses_weakened_permissions_before_sending_input() -> Result<()> {
    let mut f = Fixture::launch(&[]).await?;
    f.opened["approvalPolicy"] = json!("never");
    f.input(b"do not send\n").await?;
    f.start().await?;
    let output = f.finish().await?;
    assert!(!output.status.success());
    assert!(String::from_utf8(output.stderr)?.contains("user approval"));
    Ok(())
}

#[tokio::test]
async fn disconnect_wakes_unterminated_stdin() -> Result<()> {
    let mut f = Fixture::launch(&[]).await?;
    f.start().await?;
    f.input(b"unfinished").await?;
    f.socket.close(None).await?;
    let output = f.finish().await?;
    assert!(!output.status.success());
    assert!(String::from_utf8(output.stderr)?.contains("disconnected"));
    Ok(())
}

#[tokio::test]
async fn reconnect_after_message_before_terminal_event_shows_answer_once() -> Result<()> {
    let mut f = Fixture::launch(&["--resume", "thread-1"]).await?;
    let list = f.resume().await?;
    f.reply(
        &list,
        json!({"data":[{"id":"t","status":"inProgress","items":[
            {"id":"a", "type":"agentMessage", "text":"Only answer"}
        ]}]}),
    )
    .await?;
    f.send(completed()).await?;
    drop(f.child.stdin.take());
    let output = f.finish().await?;
    assert!(output.status.success());
    assert_eq!(output.stdout, b"Only answer\n");
    Ok(())
}

#[tokio::test]
async fn fresh_message_prints_once_with_or_without_deltas() -> Result<()> {
    for stream in [false, true] {
        let mut f = Fixture::launch(&[]).await?;
        f.start().await?;
        f.input(b"prompt\n").await?;
        let request = f.receive("turn/start").await?;
        f.reply(&request, json!({"turn":{"id":"t","status":"inProgress"}}))
            .await?;
        if stream {
            f.send(delta("thread-1", "t", "An")).await?;
            f.send(delta("thread-1", "t", "swer")).await?;
        }
        f.send(json!({"method":"item/completed","params":{
            "threadId":"thread-1","turnId":"t",
            "item":{"id":"i","type":"agentMessage","text":"Answer"}
        }}))
        .await?;
        f.send(completed()).await?;
        drop(f.child.stdin.take());
        let output = f.finish().await?;
        assert!(output.status.success());
        assert_eq!(output.stdout, b"Answer\n");
    }
    Ok(())
}
