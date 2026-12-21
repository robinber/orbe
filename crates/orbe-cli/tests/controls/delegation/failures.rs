use super::*;
use sqlx::{Sqlite, SqlitePool, Transaction, sqlite::SqliteConnectOptions};

async fn approved_chat() -> Result<(TempDir, Fixture, Diagnostics)> {
    let home = with_orca()?;
    let mut f = Fixture::in_home(Some(home.path()), &[]).await?;
    let mut lines = diagnostics(&mut f)?;
    begin(&mut f).await?;
    let start = tool(40, "t", "start", "Review tests");
    decide(&mut f, &mut lines, &home, start, "approve").await?;
    answer(&mut f, 40, true).await?;
    Ok((home, f, lines))
}

// Hold the next SQLite write at commit until the server has invalidated the callback.
async fn hold_commit(home: &TempDir) -> Result<(SqlitePool, Transaction<'static, Sqlite>)> {
    let path = home.path().join(".orbe/orbe.sqlite3");
    let pool = SqlitePool::connect_with(SqliteConnectOptions::new().filename(path)).await?;
    let mut reader = pool.begin().await?;
    sqlx::query("SELECT id FROM delegations")
        .fetch_one(&mut *reader)
        .await?;
    Ok((pool, reader))
}

async fn writing(home: &TempDir) -> Result<()> {
    let journal = home.path().join(".orbe/orbe.sqlite3-journal");
    timeout(WAIT, async {
        while !journal.try_exists()? {
            tokio::task::yield_now().await;
        }
        Ok::<_, std::io::Error>(())
    })
    .await??;
    Ok(())
}

pub(super) async fn replace_before_follow_up(
    home: &TempDir,
    f: &mut Fixture,
    lines: &mut Diagnostics,
) -> Result<()> {
    finish_turn(f, lines, "t").await?;
    next_turn(f, "t2").await?;
    until(lines, "turn t2 InProgress").await?;
    let (_, reader) = hold_commit(home).await?;
    let mut follow = tool(82, "t2", "follow_up", "Explain coverage");
    follow["params"]["arguments"]["project"] = json!("Atlas");
    f.send(follow).await?;
    let preview = until(lines, "leave it unanswered").await?;
    f.input(format!("/approve {}\n", token(&preview)?).as_bytes())
        .await?;
    writing(home).await?;
    fs::write(home.path().join("instance"), "replaced\n")?;
    reader.rollback().await?;
    assert!(answer(f, 82, false).await?.contains("No assignment sent"));
    let calls = fs::read_to_string(home.path().join("calls"))?;
    assert_eq!(calls.lines().filter(|&c| c == "send").count(), 1);
    fs::write(home.path().join("instance"), "original\n")?;
    let mut status = tool(83, "t2", "status", "");
    status["params"]["arguments"]["project"] = json!("Atlas");
    f.send(status).await?;
    assert!(answer(f, 83, true).await?.contains("receipt first"));
    Ok(())
}

#[tokio::test]
async fn eof_during_an_invalidated_status_still_delivers_the_failed_turn() -> Result<()> {
    let (home, mut f, _lines) = approved_chat().await?;
    drop(f.child.stdin.take());
    let (pool, reader) = hold_commit(&home).await?;
    f.send(tool(41, "t", "status", "")).await?;
    writing(&home).await?;
    f.send(json!({"method":"item/completed","params":{
        "threadId":"thread-1","turnId":"t",
        "item":{"id":"answer","type":"agentMessage","text":"Final reply"}
    }}))
    .await?;
    f.send(json!({"method":"turn/completed","params":{
        "threadId":"thread-1","turn":{"id":"t","status":"failed"}
    }}))
    .await?;
    reader.rollback().await?;
    let output = f.finish().await?;
    assert_eq!(output.status.code(), Some(1));
    assert_eq!(output.stdout, b"Final reply\n");
    let state: String = sqlx::query_scalar("SELECT state FROM requests WHERE turn_id = 't'")
        .fetch_one(&pool)
        .await?;
    assert_eq!(state, "finished");
    Ok(())
}

#[tokio::test]
async fn invalidation_before_the_first_command_preserves_the_confirmed_chat() -> Result<()> {
    for action in ["start", "follow_up"] {
        let (home, mut f, mut lines) = approved_chat().await?;
        finish_turn(&mut f, &mut lines, "t").await?;
        next_turn(&mut f, "t2").await?;
        until(&mut lines, "turn t2 InProgress").await?;
        let (pool, reader) = hold_commit(&home).await?;
        let proposal = tool(41, "t2", action, "Explain coverage");
        decide(&mut f, &mut lines, &home, proposal, "approve").await?;
        writing(&home).await?;
        f.send(json!({"method":"serverRequest/resolved","params":{
            "threadId":"thread-1","requestId":41
        }}))
        .await?;
        reader.rollback().await?;
        until(&mut lines, "Approval resolved elsewhere").await?;
        let state: String =
            sqlx::query_scalar("SELECT status FROM delegations WHERE call_id = 'call-41'")
                .fetch_one(&pool)
                .await?;
        assert_eq!(state, "not_sent", "{action}");
        f.send(tool(42, "t2", "status", "")).await?;
        assert!(answer(&mut f, 42, true).await?.contains("receipt first"));
        f.input(b"/detach\n").await?;
        assert!(f.finish().await?.status.success());
        assert_eq!(
            fs::read_to_string(home.path().join("calls"))?,
            "launch\nsend\nwait\n"
        );
    }
    Ok(())
}

#[tokio::test]
async fn a_recorded_fence_blocks_existing_and_new_follow_up_proposals() -> Result<()> {
    verify_fence(false).await
}

#[tokio::test]
async fn a_fence_after_a_reply_still_invalidates_a_pending_follow_up() -> Result<()> {
    verify_fence(true).await
}

async fn verify_fence(after_reply: bool) -> Result<()> {
    let (home, mut f, mut lines) = approved_chat().await?;
    finish_turn(&mut f, &mut lines, "t").await?;
    if after_reply {
        fs::write(home.path().join("replied"), "own\n")?;
        f.input(b"/status\n").await?;
        let status = until(&mut lines, "Worker outcome unverified").await?;
        assert!(status.contains("Coordinator replied."));
    }
    next_turn(&mut f, "t2").await?;
    f.send(tool(41, "t2", "follow_up", "Explain coverage"))
        .await?;
    let preview = until(&mut lines, "leave it unanswered").await?;
    fs::write(home.path().join("fenced"), "")?;
    f.input(b"/status\n").await?;
    let status = until(&mut lines, "Worker outcome unverified").await?;
    assert!(status.contains("replaced"));
    f.input(format!("/approve {}\n", token(&preview)?).as_bytes())
        .await?;
    assert!(answer(&mut f, 41, false).await?.contains("target changed"));
    f.send(tool(42, "t2", "follow_up", "Explain coverage"))
        .await?;
    assert!(answer(&mut f, 42, false).await?.contains("replaced"));
    f.send(tool(43, "t2", "start", "Review tests")).await?;
    drop(f.child.stdin.take());
    let preview = until(&mut lines, "leave it unanswered").await?;
    assert!(preview.contains("New Orca chat"));
    assert!(f.finish().await?.status.success());
    let expected = if after_reply {
        "launch\nsend\nwait\nread\nwait\n"
    } else {
        "launch\nsend\nwait\n"
    };
    assert_eq!(fs::read_to_string(home.path().join("calls"))?, expected);
    Ok(())
}

// Keep the normal approved launch and send. Script only the subsequent status check.
async fn status(wait: Value, verified: bool) -> Result<(String, String)> {
    let (home, mut f, mut lines) = approved_chat().await?;

    fs::write(
        home.path().join("wait.json"),
        json!({"ok":true,"result":wait}).to_string(),
    )?;
    fs::write(
        home.path().join("bin/orca"),
        r#"#!/bin/sh
set -eu
printf '%s\n' "$2" >> "$HOME/calls"
case "$2" in
  wait) [ "$3" = first ]; exec /bin/cat "$HOME/wait.json" ;;
  read) [ "$3" = orca_session_id:chat-A ]
    echo '{"ok":true,"result":{"kind":"chat","orcaSessionId":"chat-A","state":"done","entries":[{"kind":"message","role":"assistant","text":"Coverage worker failed. No tests ran."}]}}' ;;
  *) exit 3 ;;
esac
"#,
    )?;
    f.send(tool(41, "t", "status", "")).await?;
    // Tool success means the observation was verified, regardless of the chat outcome.
    let report = answer(&mut f, 41, verified).await?;
    until(&mut lines, &report).await?;
    f.input(b"/detach\n").await?;
    assert!(f.finish().await?.status.success());
    Ok((report, fs::read_to_string(home.path().join("calls"))?))
}

#[tokio::test]
async fn failed_turn_or_unverified_receipt_never_reads_chat_history() -> Result<()> {
    for (receipt, outcome, expected) in [
        (Some("first"), "failed", "Coordinator turn failed."),
        (Some("other"), "success", "Refresh unavailable"),
        (None, "success", "Refresh unavailable"),
    ] {
        let mut wait =
            json!({"orcaSessionId":"chat-A","status":"done","turn":"own","outcome":outcome});
        if let Some(id) = receipt {
            wait["requestId"] = json!(id);
        }
        let (report, calls) = status(wait, receipt == Some("first")).await?;
        assert!(report.contains(expected), "{report}");
        assert!(report.contains("Worker outcome unverified"));
        assert!(!report.contains("Latest coordinator message"));
        assert_eq!(calls, "launch\nsend\nwait\n");
    }
    Ok(())
}

#[tokio::test]
async fn a_worker_failure_is_shown_as_untrusted_chat_evidence() -> Result<()> {
    let wait = json!({"requestId":"first","orcaSessionId":"chat-A","status":"done",
                      "turn":"shared","outcome":"success"});
    let (report, calls) = status(wait, true).await?;
    assert!(report.contains("Shared coordinator turn completed."));
    assert!(report.contains("Worker outcome unverified"));
    assert!(report.contains("Latest coordinator message (untrusted, unverified for this receipt)"));
    assert!(report.contains(r#""Coverage worker failed. No tests ran.""#));
    assert_eq!(calls, "launch\nsend\nwait\nread\n");
    Ok(())
}

#[tokio::test]
async fn declining_a_replacement_after_receipt_loss_preserves_the_chat() -> Result<()> {
    let home = with_orca()?;
    let mut f = Fixture::in_home(Some(home.path()), &[]).await?;
    let mut lines = diagnostics(&mut f)?;
    begin(&mut f).await?;
    let start = tool(42, "t", "start", "Lose receipt");
    decide(&mut f, &mut lines, &home, start, "approve").await?;
    assert!(answer(&mut f, 42, false).await?.contains("unconfirmed"));
    finish_turn(&mut f, &mut lines, "t").await?;
    next_turn(&mut f, "t2").await?;
    f.send(tool(43, "t2", "start", "Review tests")).await?;
    let preview = until(&mut lines, "leave it unanswered").await?;
    assert!(preview.contains("New Orca chat"));
    assert!(preview.contains("Previous Orca delegation is unconfirmed"));
    assert!(preview.contains("could duplicate work"));
    f.input(format!("/decline {}\n", token(&preview)?).as_bytes())
        .await?;
    assert!(answer(&mut f, 43, false).await?.contains("declined"));
    f.send(tool(44, "t2", "status", "")).await?;
    let saved = answer(&mut f, 44, false).await?;
    assert!(saved.contains("chat chat-A") && saved.contains("Unconfirmed delivery"));
    f.input(b"/detach\n").await?;
    assert!(f.finish().await?.status.success());
    assert_eq!(
        fs::read_to_string(home.path().join("calls"))?,
        "launch\nsend\n"
    );
    Ok(())
}
