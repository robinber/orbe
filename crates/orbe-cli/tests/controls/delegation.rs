mod failures;

use std::fs;
use std::os::unix::fs::PermissionsExt;

use super::{Diagnostics, Fixture, Result, WAIT, begin, diagnostics, interrupted, token, until};
use serde_json::{Value, json};
use tempfile::TempDir;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::unix::pipe;
use tokio::process::Command;
use tokio::time::timeout;

fn with_orca() -> Result<TempDir> {
    let home = tempfile::tempdir()?;
    let bin = home.path().join("bin");
    fs::create_dir(&bin)?;
    let program = bin.join("orca");
    fs::write(home.path().join("calls"), "")?;
    fs::write(
        &program,
        r#"#!/bin/sh
set -eu
printf '%s\n' "$2" >> "$HOME/calls"
case "$2" in
  list)
    [ "$*" = "worktree list --environment local --json" ]
    read -r instance < "$HOME/instance"
    printf '{"ok":true,"result":{"truncated":false,"totalCount":1,"hostScope":{"hostIds":["local"],"omittedHostIds":[]},"worktrees":[{"path":"%s/Atlas","hostId":"local","isArchived":false,"isBare":false,"instanceId":"%s"}]}}' "$HOME" "$instance" ;;
  launch)
    target=$PWD
    if [ -f "$HOME/instance" ]; then
        target=$HOME/Atlas
        if [ -f "$HOME/swap" ]; then echo replaced > "$HOME/instance"; fi
    fi
    [ "$8" = "path:$target" ]
    if [ -p "$HOME/ready" ]; then
        printf x > "$HOME/ready"
        read -r signal < "$HOME/release"
    fi
    printf '{"ok":true,"result":{"outcome":{"kind":"structured","sessionId":"chat-A"},"worktreeId":"repo::%s"}}' "$target" ;;
  send)
    [ "$3" = orca_session_id:chat-A ]
    case "$4" in
      '--text=Review tests') receipt=first ;;
      '--text=Explain coverage') receipt=next ;;
      '--text=Lose receipt') exit 1 ;;
      *) exit 2 ;;
    esac
    printf '{"ok":true,"result":{"status":"accepted","receipt":{"kind":"chat","orcaSessionId":"chat-A","requestId":"%s"}}}' "$receipt" ;;
  wait)
    [ "$3" = first ]
    if [ -f "$HOME/fenced" ]; then
        echo '{"ok":true,"result":{"requestId":"first","orcaSessionId":"chat-A","status":"fenced"}}'
        exit 1
    fi
    if [ ! -f "$HOME/replied" ]; then
        echo '{"ok":true,"result":{"requestId":"first","orcaSessionId":"chat-A","status":"timed_out"}}'
        exit 2
    fi
    read -r turn < "$HOME/replied"
    printf '{"ok":true,"result":{"requestId":"first","orcaSessionId":"chat-A","status":"done","turn":"%s","outcome":"success"}}' "$turn" ;;
  read)
    [ "$3" = orca_session_id:chat-A ]
    echo '{"ok":true,"result":{"kind":"chat","orcaSessionId":"chat-A","state":"done","entries":[{"kind":"message","role":"assistant","text":"Coverage review started"}]}}' ;;
  *) exit 3 ;;
esac
"#,
    )?;
    fs::set_permissions(program, fs::Permissions::from_mode(0o700))?;
    Ok(home)
}

fn tool(id: u64, turn: &str, action: &str, assignment: &str) -> Value {
    json!({"method":"item/tool/call","id":id,"params":{
        "threadId":"thread-1", "turnId":turn, "callId":format!("call-{id}"),
        "namespace":null, "tool":"orbe_orca", "arguments":{"action":action,"assignment":assignment}
    }})
}

async fn answer(f: &mut Fixture, id: u64, success: bool) -> Result<String> {
    let frame = f.frame().await?;
    assert_eq!(frame["id"], id);
    assert_eq!(frame["result"]["success"], success, "{frame}");
    let item = &frame["result"]["contentItems"][0];
    assert_eq!(item["type"], "inputText");
    Ok(item["text"]
        .as_str()
        .ok_or("missing tool result")?
        .to_owned())
}

async fn decide(
    f: &mut Fixture,
    lines: &mut Diagnostics,
    home: &TempDir,
    call: Value,
    decision: &str,
) -> Result<()> {
    let calls = home.path().join("calls");
    let before = fs::read(&calls)?;
    let args = &call["params"]["arguments"];
    let target = if args["action"] == "start" {
        "New Orca chat"
    } else {
        "Existing Orca chat chat-A"
    };
    let assignment = format!("Assignment {}", args["assignment"]);
    f.send(call).await?;
    let preview = until(lines, "leave it unanswered").await?;
    assert!(preview.contains("Orca host local"));
    assert!(preview.contains(&format!("Directory {}", f.opened["cwd"])));
    assert!(preview.contains(target), "{preview}");
    assert!(preview.contains(&assignment), "{preview}");
    let id = token(&preview)?;
    assert!(preview.contains(&format!("/approve {id}")));
    assert!(preview.contains(&format!("/decline {id}")));
    f.input(b"/approve stale\n").await?;
    until(lines, "approval is stale").await?;
    assert_eq!(fs::read(calls)?, before);
    f.input(format!("/{decision} {id}\n").as_bytes()).await
}

async fn finish_turn(f: &mut Fixture, lines: &mut Diagnostics, turn: &str) -> Result<()> {
    f.send(json!({"method":"item/completed","params":{
        "threadId":"thread-1","turnId":turn,
        "item":{"id":"answer","type":"agentMessage","text":"Main reply"}
    }}))
    .await?;
    f.send(json!({"method":"turn/completed","params":{
        "threadId":"thread-1","turn":{"id":turn,"status":"completed"}
    }}))
    .await?;
    until(lines, &format!("turn {turn} Completed")).await?;
    Ok(())
}

async fn next_turn(f: &mut Fixture, turn: &str) -> Result<()> {
    f.input(b"continue\n").await?;
    let request = f.receive("turn/start").await?;
    assert_eq!(request["params"]["threadId"], "thread-1");
    assert_eq!(request["params"]["input"][0]["text"], "continue");
    f.reply(&request, json!({"turn":{"id":turn,"status":"inProgress"}}))
        .await
}

fn assistant_home(dir: &TempDir) -> Result<std::path::PathBuf> {
    let home = dir.path().canonicalize()?;
    let assistant = home.join("Library/Application Support/Orbe/Assistant");
    fs::create_dir_all(&assistant)?;
    std::os::unix::fs::symlink(&assistant, home.join("project"))?;
    fs::create_dir(home.join("Atlas"))?;
    fs::write(home.join("instance"), "original\n")?;
    Ok(home)
}

#[tokio::test]
async fn local_discovery_can_continue_without_authorizing_an_orca_target() -> Result<()> {
    let dir = with_orca()?;
    let home = assistant_home(&dir)?;
    fs::create_dir(home.join("Unlisted"))?;
    let mut f = Fixture::in_home(Some(&home), &[]).await?;
    begin(&mut f).await?;
    for (id, online) in [(70, true), (72, false)] {
        if !online {
            fs::remove_file(home.join("bin/orca"))?;
        }
        let mut list = tool(id, "t", "status", "");
        list["params"]["arguments"]["project"] = json!("");
        f.send(list).await?;
        let result = answer(&mut f, id, online).await?;
        assert!(result.contains("read-only shell"), "{result}");
        assert_eq!(result.contains("Atlas"), online);
        assert!(!result.contains("Unlisted"));

        let mut proposal = tool(id + 1, "t", "start", "Review tests");
        proposal["params"]["arguments"]["project"] = json!("Unlisted");
        f.send(proposal).await?;
        let refusal = answer(&mut f, id + 1, false).await?;
        assert!(refusal.contains("No assignment sent"));
        assert!(!refusal.contains("shell"));
    }
    f.input(b"/detach\n").await?;
    assert!(f.finish().await?.status.success());
    assert_eq!(fs::read_to_string(home.join("calls"))?, "list\nlist\n");
    Ok(())
}

#[tokio::test]
async fn a_registered_project_is_rechecked_after_approval_and_launch() -> Result<()> {
    for swap in ["before", "during", "never"] {
        let dir = with_orca()?;
        let home = assistant_home(&dir)?;
        let mut f = Fixture::in_home(Some(&home), &[]).await?;
        let mut lines = diagnostics(&mut f)?;
        begin(&mut f).await?;
        let mut proposal = tool(81, "t", "start", "Review tests");
        proposal["params"]["arguments"]["project"] = json!("aTLAS");
        f.send(proposal).await?;
        let preview = until(&mut lines, "leave it unanswered").await?;
        assert!(preview.contains("Project \"Atlas\""));
        assert!(preview.contains(&format!("Directory {:?}", home.join("Atlas"))));
        assert!(preview.contains("Assignment \"Review tests\""));
        assert_eq!(fs::read_to_string(home.join("calls"))?, "list\n");
        match swap {
            "before" => fs::write(home.join("instance"), "replaced\n")?,
            "during" => fs::write(home.join("swap"), [])?,
            _ => {}
        }
        f.input(format!("/approve {}\n", token(&preview)?).as_bytes())
            .await?;
        if swap == "before" {
            let revised = until(&mut lines, "leave it unanswered").await?;
            assert!(revised.contains("target changed"));
            assert_ne!(token(&preview)?, token(&revised)?);
            f.input(
                format!(
                    "/approve {}\n/decline {}\n",
                    token(&preview)?,
                    token(&revised)?
                )
                .as_bytes(),
            )
            .await?;
        }
        let result = answer(&mut f, 81, swap == "never").await?;
        let calls = fs::read_to_string(home.join("calls"))?;
        assert_eq!(calls.contains("launch"), swap != "before");
        assert_eq!(calls.contains("send"), swap == "never");
        assert_eq!(result.contains("receipt first"), swap == "never");
        if swap == "never" {
            failures::replace_before_follow_up(&dir, &mut f, &mut lines).await?;
        }
        f.input(b"/detach\n").await?;
        assert!(f.finish().await?.status.success());
    }
    Ok(())
}

#[tokio::test]
async fn delegates_once_continues_and_reuses_the_chat_after_restart() -> Result<()> {
    verify_chat("own", "Coordinator replied.").await
}

#[tokio::test]
async fn shared_turn_exposes_only_the_unverified_latest_coordinator_message() -> Result<()> {
    verify_chat("shared", "Shared coordinator turn completed.").await
}

async fn verify_chat(turn: &str, expected: &str) -> Result<()> {
    let home = with_orca()?;
    let calls = home.path().join("calls");
    let mut f = Fixture::in_home(Some(home.path()), &[]).await?;
    let mut lines = diagnostics(&mut f)?;
    begin(&mut f).await?;
    let start = tool(20, "t", "start", "Review tests");
    decide(&mut f, &mut lines, &home, start, "approve").await?;
    let accepted = answer(&mut f, 20, true).await?;
    assert!(accepted.contains("receipt first"), "{accepted}");
    assert!(accepted.contains("Coordinator accepted the assignment"));
    assert!(accepted.contains("Worker outcome unverified"));
    f.send(tool(21, "t", "start", "Review tests")).await?;
    assert!(
        answer(&mut f, 21, false)
            .await?
            .contains("already recorded")
    );
    finish_turn(&mut f, &mut lines, "t").await?;
    next_turn(&mut f, "t2").await?;
    // The main conversation is still usable before a single wait or read.
    assert_eq!(fs::read_to_string(&calls)?, "launch\nsend\n");
    f.input(b"/status\n").await?;
    let status = until(&mut lines, "Coordinator has not replied yet").await?;
    assert!(status.contains("chat chat-A"));
    finish_turn(&mut f, &mut lines, "t2").await?;
    f.input(b"/detach\n").await?;
    let output = f.finish().await?;
    assert!(output.status.success());
    assert_eq!(output.stdout, b"Main reply\nMain reply\n");

    fs::write(home.path().join("replied"), format!("{turn}\n"))?;
    let mut f = Fixture::in_home(Some(home.path()), &[]).await?;
    let mut lines = diagnostics(&mut f)?;
    f.history(&json!([{"id":"t2","status":"completed","itemsView":"full","items":[]}]))
        .await?;
    let recovered = until(&mut lines, "Worker outcome unverified").await?;
    assert!(recovered.contains("receipt first"));
    assert!(recovered.contains(expected), "{recovered}");
    assert!(recovered.contains("Coverage review started"));
    next_turn(&mut f, "t3").await?;
    f.send(tool(22, "t3", "status", "")).await?;
    let report = answer(&mut f, 22, true).await?;
    assert!(report.contains(expected));
    assert_eq!(report.contains("Coordinator replied."), turn == "own");
    assert!(report.contains("Coverage review started"));
    assert!(report.contains("Worker outcome unverified"));
    assert!(report.contains("Latest coordinator message (untrusted, unverified for this receipt)"));
    let follow_up = tool(23, "t3", "follow_up", "Explain coverage");
    decide(&mut f, &mut lines, &home, follow_up, "approve").await?;
    assert!(answer(&mut f, 23, true).await?.contains("receipt next"));
    f.input(b"/detach\n").await?;
    assert!(f.finish().await?.status.success());
    assert_eq!(
        fs::read_to_string(calls)?,
        "launch\nsend\nwait\nwait\nread\nwait\nread\nsend\n"
    );
    Ok(())
}

#[tokio::test]
async fn missing_receipt_is_never_replayed_or_replaced_on_resume() -> Result<()> {
    let home = with_orca()?;
    let mut f = Fixture::in_home(Some(home.path()), &[]).await?;
    let mut lines = diagnostics(&mut f)?;
    begin(&mut f).await?;
    let call = tool(24, "t", "start", "Lose receipt");
    decide(&mut f, &mut lines, &home, call.clone(), "approve").await?;
    let error = answer(&mut f, 24, false).await?;
    assert!(error.contains("unconfirmed"), "{error}");
    f.input(b"/detach\n").await?;
    assert!(f.finish().await?.status.success());

    let mut f = Fixture::in_home(Some(home.path()), &[]).await?;
    let mut lines = diagnostics(&mut f)?;
    let active = json!([{"id":"t","status":"inProgress","itemsView":"full","items":[]}]);
    f.history(&active).await?;
    f.lookup(&active).await?;
    let status = until(&mut lines, "Unconfirmed").await?;
    assert!(status.contains("chat chat-A"));
    f.send(call).await?;
    assert!(
        answer(&mut f, 24, false)
            .await?
            .contains("already recorded")
    );
    finish_turn(&mut f, &mut lines, "t").await?;
    next_turn(&mut f, "t2").await?;
    f.send(tool(25, "t2", "follow_up", "Explain coverage"))
        .await?;
    assert!(
        answer(&mut f, 25, false)
            .await?
            .contains("No confirmed Orca chat")
    );
    f.input(b"/detach\n").await?;
    assert!(f.finish().await?.status.success());
    assert_eq!(
        fs::read_to_string(home.path().join("calls"))?,
        "launch\nsend\n"
    );
    Ok(())
}

#[tokio::test]
async fn declined_or_unavailable_delegation_keeps_the_main_conversation_open() -> Result<()> {
    for (decision, expected) in [
        ("decline", "declined"),
        ("approve", "cannot start the Orca CLI"),
    ] {
        let home = with_orca()?;
        if decision == "approve" {
            fs::remove_file(home.path().join("bin/orca"))?;
        }
        let mut f = Fixture::in_home(Some(home.path()), &[]).await?;
        let mut lines = diagnostics(&mut f)?;
        begin(&mut f).await?;
        let call = tool(26, "t", "start", "Review tests");
        decide(&mut f, &mut lines, &home, call, decision).await?;
        assert!(answer(&mut f, 26, false).await?.contains(expected));
        finish_turn(&mut f, &mut lines, "t").await?;
        next_turn(&mut f, "t2").await?;
        f.input(b"/detach\n").await?;
        let output = f.finish().await?;
        assert!(output.status.success());
        assert_eq!(output.stdout, b"Main reply\n");
        assert_eq!(fs::read_to_string(home.path().join("calls"))?, "");
    }
    Ok(())
}

#[tokio::test]
async fn stale_callback_during_launch_prevents_both_send_and_tool_reply() -> Result<()> {
    for invalidation in [
        json!({"method":"serverRequest/resolved","params":{"threadId":"thread-1","requestId":27}}),
        interrupted(),
        tool(27, "t", "start", "Different assignment"),
    ] {
        let home = with_orca()?;
        let ready = home.path().join("ready");
        let release = home.path().join("release");
        assert!(
            Command::new("/usr/bin/mkfifo")
                .arg(&ready)
                .arg(&release)
                .status()
                .await?
                .success()
        );
        // Hold both ends while the shim connects, so neither side needs timing sleeps.
        let pipe = pipe::OpenOptions::new();
        let mut started = pipe.open_receiver(&ready)?;
        let _keep_ready = pipe.open_sender(&ready)?;
        let _keep_release = pipe.open_receiver(&release)?;
        let mut unblock = pipe.open_sender(&release)?;

        let mut f = Fixture::in_home(Some(home.path()), &[]).await?;
        let mut lines = diagnostics(&mut f)?;
        begin(&mut f).await?;
        let call = tool(27, "t", "start", "Review tests");
        decide(&mut f, &mut lines, &home, call, "approve").await?;
        assert_eq!(timeout(WAIT, started.read_u8()).await??, b'x');
        let conflict = invalidation["method"] == "item/tool/call";
        f.send(invalidation).await?;
        unblock.write_all(b"go\n").await?;
        if !conflict {
            f.input(b"/status\n/detach\n").await?;
            until(&mut lines, "Unconfirmed delivery").await?;
        }
        // Fixture::finish also rejects any unexpected WebSocket reply.
        let output = f.finish().await?;
        assert_eq!(output.status.success(), !conflict);
        assert_eq!(fs::read_to_string(home.path().join("calls"))?, "launch\n");
    }
    Ok(())
}

#[tokio::test]
async fn a_follow_up_that_could_not_spawn_keeps_the_last_confirmed_chat() -> Result<()> {
    for unavailable in [
        std::io::ErrorKind::NotFound,
        std::io::ErrorKind::PermissionDenied,
    ] {
        let home = with_orca()?;
        let program = home.path().join("bin/orca");
        let parked = home.path().join("parked");
        let mut f = Fixture::in_home(Some(home.path()), &[]).await?;
        let mut lines = diagnostics(&mut f)?;
        begin(&mut f).await?;
        let start = tool(40, "t", "start", "Review tests");
        decide(&mut f, &mut lines, &home, start, "approve").await?;
        assert!(answer(&mut f, 40, true).await?.contains("receipt first"));
        finish_turn(&mut f, &mut lines, "t").await?;
        next_turn(&mut f, "t2").await?;

        if unavailable == std::io::ErrorKind::NotFound {
            fs::rename(&program, &parked)?;
        } else {
            fs::set_permissions(&program, fs::Permissions::from_mode(0o600))?;
        }
        let follow = tool(41, "t2", "follow_up", "Explain coverage");
        decide(&mut f, &mut lines, &home, follow, "approve").await?;
        assert!(
            answer(&mut f, 41, false)
                .await?
                .contains("cannot start the Orca CLI")
        );
        finish_turn(&mut f, &mut lines, "t2").await?;
        f.input(b"/detach\n").await?;
        assert!(f.finish().await?.status.success());

        if unavailable == std::io::ErrorKind::NotFound {
            fs::rename(parked, &program)?;
        } else {
            fs::set_permissions(&program, fs::Permissions::from_mode(0o700))?;
        }
        let mut f = Fixture::in_home(Some(home.path()), &[]).await?;
        let mut lines = diagnostics(&mut f)?;
        f.history(&json!([{"id":"t2","status":"completed","itemsView":"full","items":[]}]))
            .await?;
        let recovered = until(&mut lines, "Worker outcome unverified").await?;
        assert!(recovered.contains("receipt first"), "{recovered}");
        f.input(b"/status\n").await?;
        let status = until(&mut lines, "Worker outcome unverified").await?;
        assert!(status.contains("chat chat-A") && status.contains("receipt first"));
        next_turn(&mut f, "t3").await?;
        assert_eq!(
            fs::read_to_string(home.path().join("calls"))?,
            "launch\nsend\nwait\nwait\n"
        );
        let follow = tool(42, "t3", "follow_up", "Explain coverage");
        decide(&mut f, &mut lines, &home, follow, "approve").await?;
        assert!(answer(&mut f, 42, true).await?.contains("receipt next"));
        f.input(b"/detach\n").await?;
        assert!(f.finish().await?.status.success());
        assert_eq!(
            fs::read_to_string(home.path().join("calls"))?,
            "launch\nsend\nwait\nwait\nsend\n"
        );
    }
    Ok(())
}

#[tokio::test]
async fn a_revised_assignment_requires_its_own_decision_before_any_launch() -> Result<()> {
    let home = with_orca()?;
    let mut f = Fixture::in_home(Some(home.path()), &[]).await?;
    let mut lines = diagnostics(&mut f)?;
    begin(&mut f).await?;
    f.send(tool(71, "t", "start", "Old assignment")).await?;
    let first = until(&mut lines, "leave it unanswered").await?;
    f.send(tool(71, "t", "start", "Review tests")).await?;
    let second = until(&mut lines, "leave it unanswered").await?;
    assert!(second.contains("Review tests") && second.contains("changed"));
    assert_ne!(token(&first)?, token(&second)?);
    f.input(format!("/approve {}\n/status\n", token(&first)?).as_bytes())
        .await?;
    let current = until(&mut lines, "leave it unanswered").await?;
    assert_eq!(token(&current)?, token(&second)?);
    assert_eq!(fs::read_to_string(home.path().join("calls"))?, "");
    f.input(format!("/approve {}\n", token(&second)?).as_bytes())
        .await?;
    assert!(answer(&mut f, 71, true).await?.contains("receipt first"));
    f.input(b"/detach\n").await?;
    assert!(f.finish().await?.status.success());
    assert_eq!(
        fs::read_to_string(home.path().join("calls"))?,
        "launch\nsend\n"
    );
    Ok(())
}
