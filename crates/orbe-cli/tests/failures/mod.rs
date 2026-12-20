use std::fs;
use std::os::unix::fs::PermissionsExt;

use serde_json::json;
use tokio::process::Command;
use tokio::time::timeout;

use super::{Fixture, Result, WAIT, lost_receipt, receipt};

#[tokio::test]
async fn unavailable_socket_does_not_launch_a_runtime_or_delegate() -> Result<()> {
    let home = tempfile::tempdir_in("/tmp")?;
    let project = home.path().join("project");
    let bin = home.path().join("bin");
    fs::create_dir(&project)?;
    fs::create_dir(&bin)?;
    for name in ["codex", "orca"] {
        let path = bin.join(name);
        fs::write(&path, "#!/bin/sh\n: > \"$HOME/launched\"\nexit 1\n")?;
        fs::set_permissions(path, fs::Permissions::from_mode(0o700))?;
    }

    let output = timeout(
        WAIT,
        Command::new(env!("CARGO_BIN_EXE_orbe"))
            .args(["--socket", "missing.sock"])
            .current_dir(project)
            .env("HOME", home.path())
            .env("PATH", bin)
            .env_remove("ORCA_CLI_COMMAND")
            .kill_on_drop(true)
            .output(),
    )
    .await??;
    assert_eq!(output.status.code(), Some(1));
    assert_eq!(output.stdout, b"");
    assert!(String::from_utf8(output.stderr)?.contains("cannot open the Codex Unix socket"));
    assert!(!home.path().join("launched").try_exists()?);
    Ok(())
}

#[tokio::test]
async fn missing_or_rejected_thread_keeps_the_unconfirmed_send_recoverable() -> Result<()> {
    let home = tempfile::tempdir()?;
    let id = lost_receipt(home.path()).await?;
    for method in ["thread/read", "thread/resume"] {
        let mut f = Fixture::in_home(Some(home.path()), &[]).await?;
        f.input(b"do not send\n").await?;
        let mut request = f.receive("thread/read").await?;
        assert_eq!(request["params"]["threadId"], "thread-1");
        if method == "thread/resume" {
            f.reply(&request, json!({"thread":f.opened["thread"]}))
                .await?;
            request = f.receive("thread/resume").await?;
            assert_eq!(request["params"]["threadId"], "thread-1");
        }
        f.send(json!({"id":request["id"], "error":{
            "code":-32602, "message":"thread unavailable at /private/rollout"
        }}))
        .await?;
        let output = f.finish().await?;
        assert_eq!(output.status.code(), Some(1));
        assert_eq!(output.stdout, b"");
        let diagnostics = String::from_utf8(output.stderr)?;
        assert!(diagnostics.contains("Saved thread unchanged"));
        assert!(diagnostics.contains(&format!("Codex rejected {method}")));
        assert!(!diagnostics.contains("/private/rollout"));
    }

    let mut f = Fixture::in_home(Some(home.path()), &[]).await?;
    let done = receipt(&id);
    f.history(&done).await?;
    f.lookup(&done).await?;
    f.input(b"/detach\n").await?;
    let output = f.finish().await?;
    assert!(output.status.success());
    assert_eq!(output.stdout, b"Recovered\n");
    Ok(())
}
