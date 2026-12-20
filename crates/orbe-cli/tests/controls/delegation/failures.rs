use super::*;

// Keep the normal approved launch and send. Script only the subsequent status check.
async fn status(wait: Value, verified: bool) -> Result<(String, String)> {
    let home = with_orca()?;
    let mut f = Fixture::in_home(Some(home.path()), &[]).await?;
    let mut lines = diagnostics(&mut f)?;
    begin(&mut f).await?;
    let start = tool(40, "t", "start", "Review tests");
    decide(&mut f, &mut lines, &home, start, "approve").await?;
    answer(&mut f, 40, true).await?;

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
