use std::fs;
use std::os::unix::fs::PermissionsExt;

use super::*;

pub(super) fn fake(script: &str) -> (tempfile::TempDir, Client) {
    let dir = tempfile::tempdir().unwrap();
    let program = dir.path().join("fake");
    fs::write(&program, format!("#!/bin/sh\nset -eu\n{script}\n")).unwrap();
    fs::set_permissions(&program, fs::Permissions::from_mode(0o700)).unwrap();
    let cli = orbe_orca::Client::new(program, None);
    (dir, Client { cli })
}

#[tokio::test]
async fn ordinary_receipts_carry_an_excerpt_but_never_a_tracked_audit_report() {
    let (_dir, client) = fake(
        r#"
        case "$2 $3" in
          "wait "*)
            [ "$4 $5" = "--timeout 1" ]
            echo '{"ok":true,"result":{"requestId":"'"$3"'","orcaSessionId":"'"${3%-*}"'","status":"done","turn":"'"${3#*-}"'","outcome":"success"}}'
            exit ;;
          "read orca_session_id:plain") text='Two bugs' ;;
          "read orca_session_id:audit") text='Done. ORBE_FINAL token run Private' ;;
        esac
        echo '{"ok":true,"result":{"kind":"chat","orcaSessionId":"'"${3#*:}"'","state":"done","entries":[{"kind":"message","role":"assistant","text":"'"$text"'"}]}}'
    "#,
    );
    let observe = async |chat: &str, turn: &str| {
        let receipt = ReceiptId::new(format!("{chat}-{turn}")).unwrap();
        client
            .observe(&ChatId::new(chat).unwrap(), &receipt, None)
            .await
            .unwrap()
    };
    for (chat, expected) in [("plain", Some("Two bugs")), ("audit", None)] {
        let Observation::ChatReplied { latest_chat_report } = observe(chat, "own").await else {
            panic!("expected a reply of its own");
        };
        assert_eq!(latest_chat_report.unwrap().as_deref(), expected);
        let Observation::ChatShared { latest_chat_report } = observe(chat, "shared").await else {
            panic!("expected a shared reply");
        };
        assert_eq!(latest_chat_report.unwrap().as_deref(), expected);
    }
    assert!(matches!(
        observe("unreadable", "own").await,
        Observation::ChatReplied {
            latest_chat_report: Err(Error::Unproven)
        }
    ));
}
