//! Exercise the real Orbe process against an isolated, scripted Unix WebSocket.

#![cfg(test)]
#![forbid(unsafe_code)]

mod controls;
mod failures;

use std::path::Path;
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
        Self::in_home(None, args).await
    }

    async fn in_home(home: Option<&Path>, args: &[&str]) -> Result<Self> {
        Self::with_stdout(home, args, Stdio::piped()).await
    }

    async fn with_stdout(home: Option<&Path>, args: &[&str], output: Stdio) -> Result<Self> {
        let dir = tempfile::tempdir_in("/tmp")?;
        let path = dir.path().join("codex.sock");
        let home = home.unwrap_or_else(|| dir.path());
        let project = home.join("project");
        std::fs::create_dir_all(&project)?;
        let cwd = project.canonicalize()?;
        let listener = UnixListener::bind(&path)?;
        let child = Command::new(env!("CARGO_BIN_EXE_orbe"))
            .arg("--socket")
            .arg(path)
            .args(args)
            .current_dir(&cwd)
            .env("HOME", home)
            // Invalid before any Mac or Keychain setup, including on a developer's machine.
            .env("ORBE_VOICE_SHORTCUT", "")
            // Tests see only a deliberately installed fake, never the developer's Orca.
            .env("PATH", home.join("bin"))
            .env_remove("ORCA_CLI_COMMAND")
            .stdin(Stdio::piped())
            .stdout(output)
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
        assert_eq!(request["params"]["capabilities"]["experimentalApi"], true);
        fixture.reply(&request, json!({})).await?;
        fixture.receive("initialized").await?;
        Ok(fixture)
    }

    async fn frame(&mut self) -> Result<Value> {
        let message = timeout(WAIT, self.socket.next()).await?.ok_or("closed")??;
        Ok(serde_json::from_str(message.to_text()?)?)
    }

    async fn receive(&mut self, method: &str) -> Result<Value> {
        let value = self.frame().await?;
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
        assert!(
            params["dynamicTools"]
                .as_array()
                .is_some_and(|tools| tools.iter().any(|tool| tool["name"] == "orbe_orca"))
        );
        self.reply(&request, self.opened.clone()).await?;
        if self.opened["approvalPolicy"] == "untrusted" {
            let read = self.receive("thread/read").await?;
            assert_eq!(
                read["params"],
                json!({"threadId":"thread-1", "includeTurns":true})
            );
            let mut thread = self.opened["thread"].clone();
            thread["turns"] = json!([]);
            self.reply(&read, json!({"thread":thread})).await?;
        }
        Ok(())
    }

    async fn history(&mut self, turns: &Value) -> Result<()> {
        let latest = self.resume().await?;
        self.reply(&latest, json!({"data":turns, "nextCursor":null}))
            .await
    }

    // Answers and exact receipts never need command output.
    async fn lookup(&mut self, turns: &Value) -> Result<()> {
        self.list("summary", 8, turns, None).await
    }

    // An uncertain send can match any user message of a turn.
    async fn search(&mut self, turns: &Value) -> Result<()> {
        self.list("full", 8, turns, None).await
    }

    async fn list(
        &mut self,
        view: &str,
        limit: u32,
        turns: &Value,
        next: Option<&str>,
    ) -> Result<()> {
        let list = self.receive("thread/turns/list").await?;
        assert_eq!(list["params"]["threadId"], "thread-1");
        assert_eq!(list["params"]["sortDirection"], "desc");
        assert_eq!(list["params"]["itemsView"], view);
        assert_eq!(list["params"]["limit"], limit);
        self.reply(&list, json!({"data":turns, "nextCursor":next}))
            .await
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
                "threadId":"thread-1","itemsView":"summary","sortDirection":"desc","limit":1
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

async fn lost_receipt(home: &Path) -> Result<String> {
    let mut f = Fixture::in_home(Some(home), &[]).await?;
    f.start().await?;
    f.input(b"first request\n").await?;
    let request = f.receive("turn/start").await?;
    let id = request["params"]["clientUserMessageId"]
        .as_str()
        .ok_or("missing client ID")?;
    assert_ne!(id, "");
    f.socket.close(None).await?;
    let output = f.finish().await?;
    assert!(!output.status.success());
    assert!(String::from_utf8(output.stderr)?.contains("send unconfirmed"));
    Ok(id.to_owned())
}

fn receipt(id: &str) -> Value {
    json!([{"id":"t", "status":"completed", "itemsView":"full", "items":[
        {"type":"userMessage", "clientId":id},
        {"type":"agentMessage", "text":"Recovered"}
    ]}])
}

#[tokio::test]
async fn lost_receipt_can_first_appear_at_completion() -> Result<()> {
    let home = tempfile::tempdir()?;
    let id = lost_receipt(home.path()).await?;
    let active = json!([{"id":"t", "status":"inProgress", "itemsView":"full", "items":[]}]);
    let done = receipt(&id);
    let mut f = Fixture::in_home(Some(home.path()), &[]).await?;
    f.history(&active).await?;
    f.search(&active).await?;
    f.send(json!({"method":"item/completed", "params":{
        "threadId":"thread-1","turnId":"t",
        "item":{"id":"a","type":"agentMessage","text":"Recovered"}
    }}))
    .await?;
    f.send(completed()).await?;
    f.search(&done).await?;
    drop(f.child.stdin.take());
    let output = f.finish().await?;
    assert!(output.status.success());
    assert_eq!(output.stdout, b"Recovered\n");
    assert!(!String::from_utf8(output.stderr)?.contains("/abandon"));

    let mut f = Fixture::in_home(Some(home.path()), &[]).await?;
    f.history(&done).await?;
    f.input(b"follow up\n/detach\n").await?;
    let request = f.receive("turn/start").await?;
    assert_eq!(request["params"]["input"][0]["text"], "follow up");
    assert_ne!(request["params"]["clientUserMessageId"], id);
    f.reply(&request, json!({"turn":{"id":"t2","status":"inProgress"}}))
        .await?;
    let output = f.finish().await?;
    assert!(output.status.success());
    assert_eq!(output.stdout, b"");
    Ok(())
}

#[tokio::test]
async fn unknown_send_blocks_input_until_explicit_release_of_the_current_id() -> Result<()> {
    let home = tempfile::tempdir()?;
    let id = lost_receipt(home.path()).await?;
    let empty = json!([]);
    let mut f = Fixture::in_home(Some(home.path()), &[]).await?;
    f.history(&empty).await?;
    f.search(&empty).await?;
    f.input(b"do not send\n/abandon stale\n").await?;
    let output = f.finish().await?;
    assert!(!output.status.success());
    let diagnostics = String::from_utf8(output.stderr)?;
    assert!(diagnostics.contains(&format!("/abandon {id}")));
    assert!(diagnostics.contains("Input not sent"));
    assert!(diagnostics.contains("expected the current unconfirmed request ID"));

    let mut f = Fixture::in_home(Some(home.path()), &[]).await?;
    f.history(&empty).await?;
    f.search(&empty).await?;
    f.input(format!("/abandon {id}\nno automatic replacement\n").as_bytes())
        .await?;
    f.search(&empty).await?;
    let output = f.finish().await?;
    assert!(output.status.success());
    assert!(String::from_utf8(output.stderr)?.contains("Request released"));

    let mut f = Fixture::in_home(Some(home.path()), &[]).await?;
    f.history(&empty).await?;
    f.input(b"/detach\n").await?;
    assert!(f.finish().await?.status.success());
    Ok(())
}

#[tokio::test]
async fn release_rechecks_history_and_recovers_a_late_receipt() -> Result<()> {
    let home = tempfile::tempdir()?;
    let id = lost_receipt(home.path()).await?;
    let done = receipt(&id);
    let mut f = Fixture::in_home(Some(home.path()), &[]).await?;
    f.history(&json!([])).await?;
    f.search(&json!([])).await?;
    f.input(format!("/abandon {id}\n").as_bytes()).await?;
    f.search(&done).await?;
    let output = f.finish().await?;
    assert!(!output.status.success());
    assert!(String::from_utf8(output.stderr)?.contains("now appears in history"));

    let mut f = Fixture::in_home(Some(home.path()), &[]).await?;
    f.history(&done).await?;
    f.search(&done).await?;
    f.input(b"/detach\n").await?;
    let output = f.finish().await?;
    assert!(output.status.success());
    assert_eq!(output.stdout, b"Recovered\n");
    Ok(())
}

#[tokio::test]
async fn competing_turn_between_snapshots_blocks_a_new_send() -> Result<()> {
    let home = tempfile::tempdir()?;
    let id = lost_receipt(home.path()).await?;
    let done = receipt(&id);
    let mut f = Fixture::in_home(Some(home.path()), &[]).await?;
    f.history(&done).await?;
    f.input(b"do not send\n").await?;
    f.search(&json!([
        {"id":"other","status":"inProgress","itemsView":"full","items":[]},
        done[0]
    ]))
    .await?;
    assert!(!f.finish().await?.status.success());
    Ok(())
}

#[tokio::test]
async fn unverified_resume_override_cannot_replace_the_workspace_binding() -> Result<()> {
    let home = tempfile::tempdir()?;
    lost_receipt(home.path()).await?;
    let output = Command::new(env!("CARGO_BIN_EXE_orbe"))
        .args(["--socket", "absent", "--resume", "other"])
        .env("HOME", home.path())
        .current_dir(home.path().join("project"))
        .output()
        .await?;
    assert!(!output.status.success());
    assert!(String::from_utf8(output.stderr)?.contains("saved thread"));
    Ok(())
}

#[tokio::test]
async fn project_aliases_and_parent_repositories_cannot_contain_the_database() -> Result<()> {
    let root = tempfile::tempdir()?;
    let project = root.path().join("project");
    let alias = root.path().join("alias");
    let sub = project.join("sub");
    std::fs::create_dir_all(&sub)?;
    std::os::unix::fs::symlink(&project, &alias)?;
    for cwd in [&project, &sub] {
        if cwd == &sub {
            std::fs::create_dir(project.join(".git"))?;
        }
        let output = Command::new(env!("CARGO_BIN_EXE_orbe"))
            .args(["--socket", "absent"])
            .env("HOME", &alias)
            .current_dir(cwd)
            .output()
            .await?;
        assert!(!output.status.success());
        assert!(String::from_utf8(output.stderr)?.contains("outside the workspace"));
        assert!(!project.join(".orbe").exists());
    }
    Ok(())
}

#[tokio::test]
async fn failed_output_keeps_an_acknowledged_answer_available() -> Result<()> {
    let home = tempfile::tempdir()?;
    let mut f = Fixture::in_home(Some(home.path()), &[]).await?;
    f.start().await?;
    f.input(b"first request\n/detach\n").await?;
    let request = f.receive("turn/start").await?;
    f.reply(&request, json!({"turn":{"id":"t", "status":"inProgress"}}))
        .await?;
    assert!(f.finish().await?.status.success());

    // A known receipt still identifies the turn when older histories lack the client ID.
    let done = json!([{"id":"t","status":"completed","itemsView":"full","items":[
        {"type":"agentMessage","text":"Recovered"}
    ]}]);
    // Give the child a pipe with no reader from the moment it starts.
    let (reader, writer) = std::io::pipe()?;
    drop(reader);
    let mut f = Fixture::with_stdout(Some(home.path()), &[], writer.into()).await?;
    f.history(&done).await?;
    f.lookup(&done).await?;
    assert!(f.finish().await?.status.success());

    let mut f = Fixture::in_home(Some(home.path()), &[]).await?;
    f.history(&done).await?;
    f.lookup(&done).await?;
    f.input(b"/detach\n").await?;
    let output = f.finish().await?;
    assert!(output.status.success());
    assert_eq!(output.stdout, b"Recovered\n");
    Ok(())
}

#[tokio::test]
async fn empty_launch_does_not_bind_a_project_to_an_unused_thread() -> Result<()> {
    let home = tempfile::tempdir()?;
    for _ in 0..2 {
        let mut f = Fixture::in_home(Some(home.path()), &[]).await?;
        f.start().await?;
        f.input(b"/detach\n").await?;
        assert!(f.finish().await?.status.success());
    }
    Ok(())
}

#[tokio::test]
async fn a_failure_while_detached_is_reported_once_and_exits_with_failure() -> Result<()> {
    let home = tempfile::tempdir()?;
    let id = lost_receipt(home.path()).await?;
    let mut failed = receipt(&id);
    failed[0]["status"] = json!("failed");
    let mut f = Fixture::in_home(Some(home.path()), &[]).await?;
    f.history(&failed).await?;
    f.search(&failed).await?;
    drop(f.child.stdin.take());
    let output = f.finish().await?;
    assert_eq!(output.status.code(), Some(1));
    assert!(String::from_utf8(output.stderr)?.contains("turn t Failed"));
    assert_eq!(output.stdout, b"Recovered\n");

    let mut f = Fixture::in_home(Some(home.path()), &[]).await?;
    f.history(&failed).await?;
    f.input(b"/detach\n").await?;
    let output = f.finish().await?;
    assert!(output.status.success());
    assert_eq!(output.stdout, b"");
    Ok(())
}

#[tokio::test]
async fn a_refused_request_never_blocks_the_next_launch_but_an_unclear_one_does() -> Result<()> {
    for (code, refused) in [(-32600, true), (-32603, false)] {
        let home = tempfile::tempdir()?;
        let mut f = Fixture::in_home(Some(home.path()), &[]).await?;
        f.start().await?;
        f.input(b"first request\n").await?;
        let request = f.receive("turn/start").await?;
        f.send(json!({"id":request["id"],"error":{"code":code,"message":"private details"}}))
            .await?;
        let output = f.finish().await?;
        assert_eq!(output.status.code(), Some(1));
        let diagnostics = String::from_utf8(output.stderr)?;
        assert_eq!(diagnostics.contains("No turn started"), refused);
        assert_eq!(diagnostics.contains("send unconfirmed"), !refused);
        assert!(!diagnostics.contains("private details"));

        let empty = json!([]);
        let mut f = Fixture::in_home(Some(home.path()), &[]).await?;
        f.history(&empty).await?;
        if refused {
            f.input(b"second request\n/detach\n").await?;
            let next = f.receive("turn/start").await?;
            assert_eq!(next["params"]["input"][0]["text"], "second request");
            assert_ne!(
                next["params"]["clientUserMessageId"],
                request["params"]["clientUserMessageId"]
            );
            f.reply(&next, json!({"turn":{"id":"t","status":"inProgress"}}))
                .await?;
        } else {
            f.search(&empty).await?;
            f.input(b"do not send\n/detach\n").await?;
        }
        let output = f.finish().await?;
        assert!(output.status.success());
        assert_eq!(
            String::from_utf8(output.stderr)?.contains("/abandon"),
            !refused
        );
    }
    Ok(())
}

// Reach a saved last answer followed by a request whose delivery is unknown.
async fn lost_after_an_answer(home: &Path) -> Result<String> {
    let mut f = Fixture::in_home(Some(home), &[]).await?;
    f.start().await?;
    f.input(b"first request\n").await?;
    let request = f.receive("turn/start").await?;
    f.reply(&request, json!({"turn":{"id":"t","status":"inProgress"}}))
        .await?;
    f.send(delta("thread-1", "t", "Answer")).await?;
    f.send(completed()).await?;
    f.input(b"lost request\n").await?;
    let request = f.receive("turn/start").await?;
    f.socket.close(None).await?;
    assert!(!f.finish().await?.status.success());
    Ok(request["params"]["clientUserMessageId"]
        .as_str()
        .ok_or("missing client ID")?
        .to_owned())
}

fn bare(ids: &[&str]) -> Value {
    ids.iter()
        .map(|id| json!({"id":id,"status":"completed","itemsView":"notLoaded","items":[]}))
        .collect()
}

#[tokio::test]
async fn an_uncertain_send_in_a_long_conversation_can_be_released() -> Result<()> {
    let home = tempfile::tempdir()?;
    let id = lost_after_an_answer(home.path()).await?;
    let latest = json!([{"id":"t","status":"completed","itemsView":"summary","items":[]}]);
    let mut f = Fixture::in_home(Some(home.path()), &[]).await?;
    f.history(&latest).await?;
    // Older pages remain, but nothing follows the last displayed answer.
    f.list("notLoaded", 8, &bare(&["t", "older"]), Some("more"))
        .await?;
    f.input(format!("/abandon {id}\n").as_bytes()).await?;
    f.list("notLoaded", 8, &bare(&["t", "older"]), Some("more"))
        .await?;
    let output = f.finish().await?;
    assert!(output.status.success());
    let diagnostics = String::from_utf8(output.stderr)?;
    assert!(diagnostics.contains(&format!("/abandon {id}")));
    assert!(diagnostics.contains("Request released"));
    Ok(())
}

#[tokio::test]
async fn recovery_reads_every_newer_turn_even_if_it_is_large_or_the_list_moves() -> Result<()> {
    let home = tempfile::tempdir()?;
    let id = lost_after_an_answer(home.path()).await?;
    let turn = |id: &str, items: Value| json!([{"id":id,"status":"completed","itemsView":"full","items":items}]);
    let mut f = Fixture::in_home(Some(home.path()), &[]).await?;
    let latest = json!([{"id":"new","status":"completed","itemsView":"summary","items":[]}]);
    f.history(&latest).await?;
    f.list("notLoaded", 8, &bare(&["new", "t", "older"]), Some("more"))
        .await?;
    // A turn added after the first pass shifts the page. The unread one still counts.
    let other = turn("newest", json!([{"type":"userMessage","clientId":"other"}]));
    f.list("full", 1, &other, Some("next")).await?;
    // The request joined a running turn, so its message is not the first one. One
    // frame exceeds the default limit of the WebSocket library.
    let joined = turn(
        "new",
        json!([
            {"type":"userMessage","clientId":"other"},
            {"type":"commandExecution","aggregatedOutput":"x".repeat(17 * 1024 * 1024)},
            {"type":"userMessage","clientId":id},
            {"type":"agentMessage","text":"Recovered"}
        ]),
    );
    f.list("full", 1, &joined, Some("more")).await?;
    f.input(b"/detach\n").await?;
    let output = f.finish().await?;
    assert!(output.status.success());
    assert_eq!(output.stdout, b"Recovered\n");
    assert!(!String::from_utf8(output.stderr)?.contains("/abandon"));
    Ok(())
}
