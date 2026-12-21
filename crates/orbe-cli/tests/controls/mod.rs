mod delegation;

use super::{Fixture, Result, WAIT};
use serde_json::{Value, json};
use tokio::io::{AsyncBufReadExt, BufReader, Lines};
use tokio::process::ChildStderr;
use tokio::time::timeout;

type Diagnostics = Lines<BufReader<ChildStderr>>;

fn diagnostics(f: &mut Fixture) -> Result<Diagnostics> {
    Ok(BufReader::new(f.child.stderr.take().ok_or("missing stderr")?).lines())
}

async fn until(lines: &mut Diagnostics, marker: &str) -> Result<String> {
    timeout(WAIT, async {
        let mut output = String::new();
        while let Some(line) = lines.next_line().await? {
            output.push_str(&line);
            output.push('\n');
            if line.contains(marker) {
                return Ok(output);
            }
        }
        Err("expected diagnostic missing".into())
    })
    .await?
}

async fn begin(f: &mut Fixture) -> Result<()> {
    f.start().await?;
    f.input(b"work\n").await?;
    let start = f.receive("turn/start").await?;
    f.reply(&start, json!({"turn":{"id":"t","status":"inProgress"}}))
        .await
}

fn command(f: &Fixture, id: u64, text: &str) -> Value {
    json!({"method":"item/commandExecution/requestApproval","id":id,"params":{
        "threadId":"thread-1", "turnId":"t", "itemId":format!("item-{id}"),
        "kind":"command", "environmentId":"local", "cwd":f.opened["cwd"], "command":text,
        "availableDecisions":["accept", "decline", "cancel"]
    }})
}

fn token(output: &str) -> Result<&str> {
    output
        .lines()
        .find_map(|line| line.strip_prefix("Approval pending "))
        .and_then(|tail| tail.split_whitespace().next())
        .ok_or_else(|| "approval token missing".into())
}

#[tokio::test]
async fn unavailable_voice_keeps_text_and_approvals_live() -> Result<()> {
    let mut f = Fixture::launch(&["--voice"]).await?;
    let mut lines = diagnostics(&mut f)?;
    f.start().await?;
    until(&mut lines, "Voice off (").await?;
    f.input(b"work\n").await?;
    let request = f.receive("turn/start").await?;
    assert_eq!(request["params"]["input"][0]["text"], "work");
    f.reply(&request, json!({"turn":{"id":"t","status":"inProgress"}}))
        .await?;
    f.send(command(&f, 20, "cat first.txt")).await?;
    until(&mut lines, "leave it unanswered").await?;
    f.input(b"/voice on\n").await?;
    until(&mut lines, "Voice off (").await?;
    f.input(b"/voice off\n/detach\n").await?;
    // Fixture::finish rejects any unexpected approval or interruption.
    let result = f.finish().await?;
    assert!(result.status.success());
    assert_eq!(result.stdout, b"");
    Ok(())
}

#[tokio::test]
async fn voice_requires_explicit_opt_in_at_launch() -> Result<()> {
    let mut f = Fixture::launch(&[]).await?;
    f.start().await?;
    f.input(b"/voice on\n/detach\n").await?;
    let result = f.finish().await?;
    assert!(result.status.success());
    assert!(String::from_utf8(result.stderr)?.contains("Start Orbe with --voice"));
    Ok(())
}

#[tokio::test]
async fn explicit_decisions_reply_once_to_the_named_command() -> Result<()> {
    let mut f = Fixture::launch(&[]).await?;
    let mut lines = diagnostics(&mut f)?;
    begin(&mut f).await?;
    f.send(super::delta("thread-1", "t", "Checking files"))
        .await?;
    f.send(command(&f, 20, "cat first.txt")).await?;
    let first = until(&mut lines, "leave it unanswered").await?;
    let a = token(&first)?;
    assert!(first.contains("\n\nApproval pending"));
    assert!(first.contains("Command \"cat first.txt\""));
    assert!(first.contains(&format!("Directory {}", f.opened["cwd"])));
    assert!(first.contains(&format!("/approve {a}")));
    f.send(command(&f, 31, "cat second.txt")).await?;
    let second = until(&mut lines, "leave it unanswered").await?;
    let b = token(&second)?;
    assert!(second.contains(&format!("/decline {b}")));
    assert_ne!(a, b);
    f.input(
        format!(
            "yes\n/approve\n/approve {a} extra\n/decline {b}\n/approve {a}\n/approve {a}\n/detach\n"
        )
        .as_bytes(),
    )
    .await?;
    assert_eq!(
        f.frame().await?,
        json!({"id":31,"result":{"decision":"decline"}})
    );
    assert_eq!(
        f.frame().await?,
        json!({"id":20,"result":{"decision":"accept"}})
    );
    let log = until(&mut lines, "approval is stale").await?;
    assert!(log.contains("Input not sent"));
    let output = f.finish().await?;
    assert!(output.status.success());
    assert_eq!(output.stdout, b"Checking files");
    Ok(())
}

#[tokio::test]
async fn eof_and_stale_or_resolved_tokens_leave_commands_unanswered() -> Result<()> {
    let home = tempfile::tempdir()?;
    let mut f = Fixture::in_home(Some(home.path()), &[]).await?;
    let mut lines = diagnostics(&mut f)?;
    begin(&mut f).await?;
    f.send(command(&f, 27, "cat sample.txt")).await?;
    drop(f.child.stdin.take());
    let first = until(&mut lines, "leave it unanswered").await?;
    let stale = token(&first)?;
    assert!(f.finish().await?.status.success());

    let mut f = Fixture::in_home(Some(home.path()), &[]).await?;
    let mut lines = diagnostics(&mut f)?;
    let active = json!([{"id":"t", "status":"inProgress", "itemsView":"full", "items":[]}]);
    f.history(&active).await?;
    f.lookup(&active).await?;
    f.send(command(&f, 27, "cat sample.txt")).await?;
    let again = until(&mut lines, "leave it unanswered").await?;
    let id = token(&again)?;
    assert_ne!(id, stale);
    f.input(format!("/approve {stale}\n/status\n").as_bytes())
        .await?;
    let status = until(&mut lines, "leave it unanswered").await?;
    assert!(status.contains("approval is stale"));
    assert!(status.contains(&format!("/approve {id}")));

    // Queue a server-side resolution while the CLI waits on another RPC.
    f.input(format!("/history\n/approve {id}\n/detach\n").as_bytes())
        .await?;
    let list = f.receive("thread/turns/list").await?;
    f.send(json!({"method":"serverRequest/resolved","params":{
        "threadId":"thread-1","requestId":27
    }}))
    .await?;
    f.reply(&list, json!({"data":active,"nextCursor":null}))
        .await?;
    let log = until(&mut lines, "approval is stale").await?;
    assert!(log.contains("Approval resolved elsewhere"));
    assert!(f.finish().await?.status.success());
    Ok(())
}

#[tokio::test]
async fn stop_turn_requires_the_named_approval_to_still_be_pending() -> Result<()> {
    let mut f = Fixture::launch(&[]).await?;
    let mut lines = diagnostics(&mut f)?;
    begin(&mut f).await?;
    f.send(command(&f, 20, "cat first.txt")).await?;
    let first = until(&mut lines, "leave it unanswered").await?;
    let stale = token(&first)?;
    f.send(json!({"method":"serverRequest/resolved","params":{
        "threadId":"thread-1","requestId":20
    }}))
    .await?;
    f.send(command(&f, 21, "cat second.txt")).await?;
    let second = until(&mut lines, "leave it unanswered").await?;
    let current = token(&second)?;
    f.input(format!("/interrupt {stale}\n").as_bytes()).await?;
    until(&mut lines, "approval is stale").await?;
    f.input(format!("/interrupt {current}\n").as_bytes())
        .await?;
    let interrupt = f.receive("turn/interrupt").await?;
    assert_eq!(
        interrupt["params"],
        json!({"threadId":"thread-1","turnId":"t"})
    );
    f.reply(&interrupt, json!({})).await?;
    f.send(interrupted()).await?;
    until(&mut lines, "turn t Interrupted").await?;
    f.input(b"/detach\n").await?;
    assert!(f.finish().await?.status.success());
    Ok(())
}

#[tokio::test]
async fn unavailable_decisions_never_grant_or_cancel_permissions() -> Result<()> {
    let mut f = Fixture::launch(&[]).await?;
    let mut lines = diagnostics(&mut f)?;
    begin(&mut f).await?;
    let mut request = command(&f, 15, "cat sample.txt");
    request["params"]["availableDecisions"] =
        json!(["accept", {"acceptWithExecpolicyAmendment":{}}, "cancel"]);
    f.send(request).await?;
    let output = until(&mut lines, "leave it unanswered").await?;
    assert!(output.contains("/approve"));
    assert!(!output.contains("/decline"));
    f.input(format!("/decline {}\n", token(&output)?).as_bytes())
        .await?;
    until(&mut lines, "decision unavailable").await?;

    f.send(command(&f, 16, "cat file\n\u{1b}[2J")).await?;
    let preview = until(&mut lines, "leave it unanswered").await?;
    assert!(!preview.contains('\u{1b}'));
    assert!(preview.contains("cat file\\n\\u{1b}[2J"));
    assert!(!preview.contains("/approve"));
    f.input(format!("/approve {}\n/detach\n", token(&preview)?).as_bytes())
        .await?;
    until(&mut lines, "decision unavailable").await?;
    let output = f.finish().await?;
    assert!(output.status.success());
    assert_eq!(output.stdout, b"");
    Ok(())
}

fn interrupted() -> Value {
    json!({"method":"turn/completed","params":{
        "threadId":"thread-1", "turn":{"id":"t","status":"interrupted"}
    }})
}

#[tokio::test]
async fn history_steering_and_interruption_keep_the_attached_turn() -> Result<()> {
    let mut f = Fixture::launch(&[]).await?;
    let mut lines = diagnostics(&mut f)?;
    begin(&mut f).await?;
    f.input(b"/status\n/history\n/steer focus on tests\n/interrupt\n")
        .await?;
    f.lookup(&json!([
        {"id":"t","status":"inProgress","itemsView":"full","items":[]},
        {"id":"prior","status":"completed","itemsView":"full","items":[
            {"type":"userMessage","text":"private prompt"},
            {"type":"agentMessage","text":"prior\u{1b}\u{202e} reply"}
        ]}
    ]))
    .await?;
    let steer = f.receive("turn/steer").await?;
    assert_eq!(
        steer["params"],
        json!({
            "threadId":"thread-1", "expectedTurnId":"t",
            "input":[{"type":"text","text":"focus on tests","text_elements":[]}]
        })
    );
    f.reply(&steer, json!({"turnId":"t"})).await?;
    let interrupt = f.receive("turn/interrupt").await?;
    assert_eq!(
        interrupt["params"],
        json!({"threadId":"thread-1","turnId":"t"})
    );
    f.reply(&interrupt, json!({})).await?;
    f.send(interrupted()).await?;
    let log = until(&mut lines, "turn t Interrupted").await?;
    assert!(log.contains("turn prior Completed"));
    assert!(log.contains("Interruption requested"));
    assert!(!log.contains("private prompt"));
    f.input(b"/interrupt\n/steer stale\n/detach\n").await?;
    until(&mut lines, "No active turn").await?;
    let output = f.finish().await?;
    assert!(output.status.success());
    assert_eq!(output.stdout, b"prior reply\n\n");
    Ok(())
}

#[tokio::test]
async fn stale_steer_receipt_and_a_queued_finish_cannot_target_another_turn() -> Result<()> {
    let mut f = Fixture::launch(&[]).await?;
    begin(&mut f).await?;
    f.input(b"/steer redirect\n/history\n/interrupt\n/detach\n")
        .await?;
    let steer = f.receive("turn/steer").await?;
    f.reply(&steer, json!({"turnId":"other"})).await?;
    let list = f.receive("thread/turns/list").await?;
    f.send(interrupted()).await?;
    f.reply(&list, json!({"data":[],"nextCursor":null})).await?;
    let output = f.finish().await?;
    assert!(output.status.success());
    let log = String::from_utf8(output.stderr)?;
    assert!(log.contains("turn is no longer active"));
    assert!(!log.contains("Steering sent"));
    assert!(log.contains("No active turn"));
    Ok(())
}

#[tokio::test]
async fn separate_messages_preserve_deltas_and_completed_text_after_rejoin() -> Result<()> {
    for resume in [false, true] {
        let mut f = if resume {
            let mut f = Fixture::launch(&["--resume", "thread-1"]).await?;
            f.history(&json!([{"id":"t","status":"inProgress","items":[]}]))
                .await?;
            f
        } else {
            let mut f = Fixture::launch(&[]).await?;
            begin(&mut f).await?;
            f
        };
        let complete = |id: &str, text: &str| {
            json!({"method":"item/completed","params":{
                "threadId":"thread-1","turnId":"t","item":{"id":id,"type":"agentMessage","text":text}
            }})
        };
        f.send(super::delta("thread-1", "t", "Checking.")).await?;
        f.send(complete("i", "Checking.")).await?;
        for fragment in ["Report", " ready."] {
            let mut delta = super::delta("thread-1", "t", fragment);
            delta["params"]["itemId"] = json!("report");
            f.send(delta).await?;
        }
        f.send(complete("report", "Report ready.")).await?;
        f.send(complete("summary", "Two changes.\n")).await?;
        f.send(complete("result", "Tests passed.")).await?;
        f.send(super::completed()).await?;
        drop(f.child.stdin.take());
        let output = f.finish().await?;
        assert!(output.status.success());
        assert_eq!(
            output.stdout,
            b"Checking.\nReport ready.\nTwo changes.\nTests passed.\n"
        );
    }
    Ok(())
}

#[tokio::test]
async fn terminal_history_closes_controls_but_still_delivers_final_output() -> Result<()> {
    let mut f = Fixture::launch(&[]).await?;
    let mut lines = diagnostics(&mut f)?;
    begin(&mut f).await?;
    f.input(b"/history\n/status\n").await?;
    f.lookup(&json!([{"id":"t","status":"completed","items":[]}]))
        .await?;
    until(&mut lines, "turn t Completed").await?;
    let status = until(&mut lines, "turn t ").await?;
    assert!(!status.contains("InProgress"));
    assert!(status.contains("Controls closed"));
    assert!(status.contains("waiting for the final event"));
    f.input(b"too soon\n").await?;
    let blocked = until(&mut lines, "Input not sent").await?;
    assert!(!blocked.contains("/steer"));

    f.send(super::delta("thread-1", "t", "Final answer"))
        .await?;
    f.send(super::completed()).await?;
    until(&mut lines, "turn t Completed").await?;
    f.input(b"/status\n/detach\n").await?;
    until(&mut lines, "No active turn").await?;
    let output = f.finish().await?;
    assert!(output.status.success());
    assert_eq!(output.stdout, b"Final answer\n");
    Ok(())
}
