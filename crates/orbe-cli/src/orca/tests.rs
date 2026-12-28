use std::fs;
use std::os::unix::fs::PermissionsExt;

use super::*;

pub(super) fn fake(script: &str) -> (tempfile::TempDir, Client) {
    let dir = tempfile::tempdir().unwrap();
    let program = dir.path().join("fake");
    fs::write(&program, format!("#!/bin/sh\nset -eu\n{script}\n")).unwrap();
    fs::set_permissions(&program, fs::Permissions::from_mode(0o700)).unwrap();
    (
        dir,
        Client {
            program,
            ..Client::local()
        },
    )
}

#[tokio::test]
async fn discovery_requires_a_complete_local_registry_and_top_level_instance() {
    use serde_json::json;
    let row = json!({"hostId":"local","isArchived":false,"isBare":false,"path":"/Atlas","instanceId":"id","displayName":"main"});
    let mut result = json!({
        "worktrees":[row,{"hostId":"ssh"},{"hostId":"local","isArchived":true},
            {"hostId":"local","isArchived":false,"isBare":true}],
        "truncated":false,"totalCount":4,"hostScope":{"hostIds":["local","ssh"],"omittedHostIds":[]}
    });
    let (_dir, client) = fake(&format!(
        r#"[ "$*" = "worktree list --environment local --json" ]
        echo '{{"ok":true,"result":{result}}}'"#
    ));
    assert_eq!(
        client.worktrees().await.unwrap(),
        [Project::new("/Atlas", "id").unwrap()]
    );
    for (key, value) in [
        ("truncated", json!(true)),
        ("totalCount", json!(5)),
        (
            "hostScope",
            json!({"hostIds":["local"],"omittedHostIds":["other"]}),
        ),
    ] {
        let mut bad = result.clone();
        bad[key] = value;
        assert!(worktrees(&bad).is_err());
    }
    result["worktrees"][0]["instanceId"] = Value::Null;
    assert!(worktrees(&result).is_err());
}

#[tokio::test]
async fn launches_empty_then_sends_once_and_follows_up_in_place() {
    let (dir, client) = fake(
        r#"
        printf '%s\n' "$2" >> "$0.calls"
        case "$2" in
          launch)
            [ "$#" = 11 ] && [ "$*" = "agent launch --agent codex --surface chat --worktree path:/work tree --environment local --json" ] || exit 3
            echo '{"ok":true,"result":{"outcome":{"kind":"structured","sessionId":"chat-1"},"worktreeId":"repo::/work tree"}}' ;;
          send)
            [ "$#" = 7 ] && [ "$1 $3 $5 $6 $7" = "agent orca_session_id:chat-1 --environment local --json" ] || exit 3
            case "$4" in
              '--text=--environment=remote $(echo hello)') req=first ;;
              '--text=Follow up') req=second ;;
              *) exit 3 ;;
            esac
            echo '{"ok":true,"result":{"status":"accepted","receipt":{"kind":"chat","orcaSessionId":"chat-1","chat":{"sessionId":"chat-1"},"requestId":"'"$req"'"}}}' ;;
          wait)
            [ "$*" = "agent wait first --timeout 1 --environment local --json" ]
            echo '{"ok":true,"result":{"requestId":"first","orcaSessionId":"chat-1","status":"done","turn":"own","outcome":"success"}}' ;;
          read)
            [ "$*" = "agent read orca_session_id:chat-1 --limit 20 --environment local --json" ]
            echo '{"ok":true,"result":{"kind":"chat","orcaSessionId":"chat-1","state":"done","entries":[{"kind":"message","role":"assistant","text":"Earlier"},{"kind":"tool","text":"No"},{"kind":"message","role":"assistant","text":"Started a review"}]}}' ;;
        esac
    "#,
    );
    let chat = client.launch(Path::new("/work tree")).await.unwrap();
    let request = client
        .send(&chat, "--environment=remote $(echo hello)")
        .await
        .unwrap();
    assert_eq!(request.as_str(), "first");
    let Ok(Observation::ChatReplied { latest_chat_report }) =
        client.observe(&chat, &request, None).await
    else {
        panic!("missing reply");
    };
    assert_eq!(
        latest_chat_report.unwrap().as_deref(),
        Some("Started a review")
    );
    assert_eq!(
        client.send(&chat, "Follow up").await.unwrap().as_str(),
        "second"
    );
    assert_eq!(
        fs::read_to_string(dir.path().join("fake.calls")).unwrap(),
        "launch\nsend\nwait\nread\nsend\n"
    );
}

#[tokio::test]
async fn rejects_invalid_inputs_before_spawning() {
    let dir = tempfile::tempdir().unwrap();
    let client = Client {
        program: dir.path().join("missing"),
        ..Client::local()
    };
    let chat = ChatId::new("x").unwrap();
    for text in ["  ", "\0", &"x".repeat(65537)] {
        assert!(matches!(client.send(&chat, text).await, Err(Error::Input)));
    }
    assert!(matches!(
        client.launch(Path::new("relative")).await,
        Err(Error::Workspace)
    ));
    assert!(matches!(
        client.send(&chat, "task").await,
        Err(Error::Spawn(_))
    ));
}

#[tokio::test]
async fn requires_structured_workspace_and_matching_receipt() {
    for result in [
        r#"{"outcome":{"kind":"structured","sessionId":"--flag"},"worktreeId":"repo::/work"}"#,
        r#"{"status":"accepted","receipt":{"kind":"chat","orcaSessionId":"x","requestId":"--flag"}}"#,
        r#"{"outcome":{"kind":"structured","sessionId":"x"},"worktreeId":"repo::/wrong::/work"}"#,
        r#"{"outcome":{"kind":"terminal","sessionId":"x"},"worktreeId":"repo::/work"}"#,
        r#"{"outcome":{"kind":"structured","sessionId":"x"},"worktreeId":"repo::/work","environment":"remote"}"#,
        r#"{"status":"accepted","receipt":{"kind":"chat","orcaSessionId":"other","requestId":"req"}}"#,
        r#"{"status":"accepted","receipt":{"kind":"chat","orcaSessionId":"x","requestId":"req","chat":{"sessionId":"other"}}}"#,
        r#"{"status":"accepted","receipt":{"kind":"chat","orcaSessionId":"x"}}"#,
        r#"{"status":"rejected","receipt":{"kind":"chat","orcaSessionId":"x","requestId":"req"}}"#,
    ] {
        let (_dir, client) = fake(&format!(r#"echo '{{"ok":true,"result":{result}}}'"#));
        assert!(client.launch(Path::new("/work")).await.is_err());
        assert!(
            client
                .send(&ChatId::new("x").unwrap(), "task")
                .await
                .is_err()
        );
    }
}

#[tokio::test]
async fn matches_wait_status_to_both_ids_exit_code_and_turn_ownership() {
    let (_dir, client) = fake(
        r#"
        [ "$2" = wait ]
        req=$3 chat=x status=done turn=own outcome=success code=0
        case "$req" in
            other) chat=y ;;
            stale) req=other ;;
            foreign) turn=other ;;
            shared) turn=shared ;;
            shared_failure) turn=shared outcome=failed ;;
            missing_chat) echo '{"ok":true,"result":{"requestId":"missing_chat","status":"done","turn":"shared","outcome":"success"}}'; exit 0 ;;
            missing_req) echo '{"ok":true,"result":{"orcaSessionId":"x","status":"done","turn":"shared","outcome":"success"}}'; exit 0 ;;
            failed|interrupted) outcome=$req ;;
            timed_out) status=$req code=2 ;;
            wrong_exit) code=2 ;;
            refused|fenced|unproven) status=$req code=1 ;;
        esac
        printf '{"ok":true,"result":{"requestId":"%s","orcaSessionId":"%s","status":"%s","turn":"%s","outcome":"%s"}}' "$req" "$chat" "$status" "$turn" "$outcome"
        exit "$code"
    "#,
    );
    let chat = ChatId::new("x").unwrap();
    let wait = async |id| {
        client
            .observe(&chat, &ReceiptId::new(id).unwrap(), None)
            .await
    };
    assert!(matches!(wait("timed_out").await, Ok(Observation::TimedOut)));
    assert!(matches!(wait("refused").await, Ok(Observation::Refused)));
    assert!(matches!(wait("fenced").await, Ok(Observation::Fenced)));
    assert!(matches!(wait("failed").await, Ok(Observation::Failed)));
    assert!(matches!(
        wait("interrupted").await,
        Ok(Observation::Interrupted)
    ));
    for id in [
        "other",
        "stale",
        "foreign",
        "unproven",
        "wrong_exit",
        "shared_failure",
        "missing_chat",
        "missing_req",
    ] {
        assert!(matches!(wait(id).await, Err(Error::Unproven)));
    }
    assert!(matches!(
        wait("shared").await,
        Ok(Observation::ChatShared {
            latest_chat_report: Err(Error::Unproven)
        })
    ));
    assert!(matches!(
        wait("confirmed").await,
        Ok(Observation::ChatReplied {
            latest_chat_report: Err(Error::Unproven)
        })
    ));
}

#[tokio::test]
async fn rejects_stale_unfinished_and_foreign_chat_reports() {
    let (_dir, client) = fake(
        r#"
        chat=x state=done role=assistant
        case "$3" in
            orca_session_id:running) chat=running state=running ;;
            orca_session_id:user) chat=user role=user ;;
        esac
        printf '{"ok":true,"result":{"kind":"chat","orcaSessionId":"%s","state":"%s","entries":[{"kind":"message","role":"assistant","text":"old"},{"kind":"message","role":"%s","text":"new"}]}}' "$chat" "$state" "$role"
    "#,
    );
    for id in ["running", "user"] {
        assert_eq!(client.read(&ChatId::new(id).unwrap()).await.unwrap(), None);
    }
    assert!(client.read(&ChatId::new("other").unwrap()).await.is_err());
}

#[tokio::test]
async fn bounds_child_lifetime_and_output_and_redacts_errors() {
    let (_dir, mut client) = fake("exec /bin/sleep 60");
    client.deadline = Duration::from_millis(5);
    assert!(matches!(
        client.launch(Path::new("/work")).await,
        Err(Error::Timeout)
    ));
    let (_dir, client) = fake("exec /usr/bin/yes");
    assert!(matches!(
        client.launch(Path::new("/work")).await,
        Err(Error::Overflow)
    ));
    let (dir, client) = fake("echo call >> \"$0.calls\"\necho secret >&2\necho secret");
    let error = client
        .send(&ChatId::new("x").unwrap(), "secret")
        .await
        .unwrap_err();
    assert!(!format!("{error} {error:?}").contains("secret"));
    assert_eq!(
        fs::read_to_string(dir.path().join("fake.calls")).unwrap(),
        "call\n"
    );
}

#[tokio::test]
async fn cancelling_drops_the_cli_even_while_it_holds_stdout_open() {
    // The child holds the only writer after the ready byte. EOF proves it exited.
    let (dir, client) = fake("exec 3>\"$0.pipe\"\nprintf x >&3\nexec /bin/sleep 60");
    let path = dir.path().join("fake.pipe");
    assert!(
        Command::new("/usr/bin/mkfifo")
            .arg(&path)
            .status()
            .await
            .unwrap()
            .success()
    );
    let pipe = tokio::net::unix::pipe::OpenOptions::new();
    let mut reader = pipe.open_receiver(&path).unwrap();
    let hold_open = pipe.open_sender(&path).unwrap();
    timeout(Duration::from_secs(5), async {
        tokio::select! {
            _ = client.launch(Path::new("/work")) => panic!("child exited before cancellation"),
            byte = reader.read_u8() => assert_eq!(byte.unwrap(), b'x'),
        }
        drop(hold_open);
        // A named pipe on macOS need not send a new readiness event on EOF.
        loop {
            match rustix::io::read(&reader, &mut [0]) {
                Ok(0) => break,
                Err(rustix::io::Errno::AGAIN) => tokio::task::yield_now().await,
                unexpected => panic!("unexpected pipe result {unexpected:?}"),
            }
        }
    })
    .await
    .unwrap();
}
