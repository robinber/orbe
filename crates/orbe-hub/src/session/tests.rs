use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::sync::Arc;

use tempfile::TempDir;
use tokio::sync::Notify;
use tokio::time::timeout;

use super::*;
use crate::link::link;

// Logs each call and numbers each message. A turn ends once its file exists,
// with the status the file holds.
const ORCA: &str = r#"#!/bin/sh
cd "$(dirname "$0")" || exit 1
printf '%s|' "$@" >> calls; echo >> calls
chat=chat-1
case "$2" in
launch) printf '{"ok":true,"result":{"worktreeId":"repo::%s","outcome":{"kind":"structured","sessionId":"%s"},"receipt":{"mode":"structured"}}}' "$(cat project)" "$chat" ;;
send) printf '{"ok":true,"result":{"status":"accepted","receipt":{"kind":"chat","orcaSessionId":"%s","requestId":"turn-%s"}}}' "$chat" "$(grep -c 'agent|send|' calls)" ;;
wait) [ ! -e outage ] || { rm outage; exit 1; }
  while [ ! -s "$3" ]; do sleep 0.02; done
  status=$(cat "$3")
  printf '{"ok":true,"result":{"requestId":"%s","orcaSessionId":"%s","status":"%s","turn":"%s","outcome":"success"}}' "$3" "$chat" "$status" "$(cat turn)"
  [ "$status" = done ] ;;
read) printf '{"ok":true,"result":{"orcaSessionId":"%s","kind":"chat","state":"done","entries":[{"kind":"message","role":"assistant","text":"Tout est relu."}]}}' "$chat" ;;
esac
"#;

struct Fixture {
    dir: TempDir,
    client: Client,
}

impl Fixture {
    fn new() -> Self {
        let dir = tempfile::tempdir().unwrap();
        let program = dir.path().join("orca");
        fs::write(&program, ORCA).unwrap();
        fs::set_permissions(&program, fs::Permissions::from_mode(0o700)).unwrap();
        fs::write(dir.path().join("project"), dir.path().to_str().unwrap()).unwrap();
        fs::write(dir.path().join("turn"), "own").unwrap();
        let client = Client::new(program, None);
        Self { dir, client }
    }

    fn calls(&self) -> String {
        fs::read_to_string(self.dir.path().join("calls")).unwrap_or_default()
    }

    fn finish(&self, turn: u32) {
        self.end(turn, "done");
    }

    fn end(&self, turn: u32, status: &str) {
        fs::write(self.dir.path().join(format!("turn-{turn}")), status).unwrap();
    }

    async fn called(&self, text: &str) {
        while !self.calls().contains(text) {
            sleep(Duration::from_millis(5)).await;
        }
    }

    async fn run(&self, chat: &mut Option<ChatId>, link: &mut Link) -> Result<State, Error> {
        let work = run(&self.client, "claude", self.dir.path(), "Relis", chat, link);
        timeout(Duration::from_secs(10), work).await.unwrap()
    }
}

#[tokio::test]
async fn a_request_opens_one_session_and_follow_ups_reuse_it() {
    let fixture = Fixture::new();
    fixture.finish(1);
    fixture.finish(2);
    let mut chat = None;
    for launches in [1, 1] {
        let (mut link, _handle) = link(Arc::new(Notify::new()));
        let state = fixture.run(&mut chat, &mut link).await.unwrap();
        assert_eq!(state, State::Done("Tout est relu.".into()));
        assert_eq!(chat, Some(ChatId::new("chat-1").unwrap()));
        assert_eq!(fixture.calls().matches("agent|launch|").count(), launches);
    }
    assert!(fixture.calls().contains("--agent|claude|--surface|chat|"));
    // The same words typed in Orca lack this ending.
    let sent = format!("--text=Relis{SPOKEN}|");
    assert_eq!(fixture.calls().matches(&sent).count(), 2);
}

#[tokio::test]
async fn a_correction_or_a_stop_is_followed_until_its_own_turn_ends() {
    for (order, expected) in [
        (
            Order::Steer("Plutôt le README".into()),
            State::Done("Tout est relu.".into()),
        ),
        (Order::Stop, State::Stopped),
    ] {
        let fixture = Fixture::new();
        let (mut link, handle) = link(Arc::new(Notify::new()));
        let user = async {
            fixture.called("agent|wait|turn-1|").await;
            handle.orders.send(order).unwrap();
            fixture.called("--now|").await;
            fixture.finish(1);
            fixture.called("agent|wait|turn-2|").await;
            assert!(!fixture.calls().contains("agent|read|"));
            fixture.finish(2);
        };
        let mut chat = None;
        let (state, ()) = tokio::join!(fixture.run(&mut chat, &mut link), user);
        assert_eq!(state.unwrap(), expected);
        assert!(chat.is_some());
        let corrected = format!("--text=Plutôt le README{SPOKEN}|--now|");
        assert_eq!(
            fixture.calls().contains(&corrected),
            matches!(expected, State::Done(_))
        );
    }
}

#[tokio::test]
async fn a_stop_without_confirmation_is_not_reported_as_one() {
    let chat = ChatId::new("chat-1").unwrap();
    let fixture = Fixture::new();
    let ended = stop(&fixture.client, &chat, Duration::from_millis(500)).await;
    assert!(matches!(ended, Err(Error::Agent(reason)) if reason == UNSTOPPED));
    assert!(fixture.calls().contains("--now|"));

    let fixture = Fixture::new();
    let (mut link, handle) = link(Arc::new(Notify::new()));
    fixture.end(2, "refused");
    let user = async {
        fixture.called("agent|wait|turn-1|").await;
        handle.orders.send(Order::Stop).unwrap();
    };
    let mut slot = Some(chat);
    let (state, ()) = tokio::join!(fixture.run(&mut slot, &mut link), user);
    assert!(matches!(state, Err(Error::Agent(reason)) if reason == UNSTOPPED));
}

#[tokio::test]
async fn a_stop_that_arrives_first_prevents_the_message() {
    let fixture = Fixture::new();
    let (mut link, handle) = link(Arc::new(Notify::new()));
    handle.orders.send(Order::Stop).unwrap();
    let state = fixture.run(&mut None, &mut link).await;
    assert_eq!(state.unwrap(), State::Stopped);
    assert!(!fixture.calls().contains("agent|send|"));
}

#[tokio::test]
async fn a_replaced_conversation_cannot_be_continued() {
    let fixture = Fixture::new();
    fixture.end(1, "fenced");
    let (mut link, _handle) = link(Arc::new(Notify::new()));
    let mut chat = None;
    let state = fixture.run(&mut chat, &mut link).await;
    assert!(matches!(state, Err(Error::Agent(reason)) if reason.contains("replaced")));
    assert_eq!(chat, None);
}

#[tokio::test]
async fn an_answer_shared_with_a_message_from_elsewhere_is_withheld() {
    let fixture = Fixture::new();
    fs::write(fixture.dir.path().join("turn"), "shared").unwrap();
    fixture.finish(1);
    let (mut link, _handle) = link(Arc::new(Notify::new()));
    let state = fixture.run(&mut None, &mut link).await;
    assert!(matches!(state, Err(Error::Agent(reason)) if reason == MIXED));
    assert!(!fixture.calls().contains("agent|read|"));
}

#[tokio::test]
async fn an_answer_without_its_request_is_withheld_after_an_outage() {
    let fixture = Fixture::new();
    fs::write(fixture.dir.path().join("outage"), []).unwrap();
    fixture.finish(1);
    let (mut link, _handle) = link(Arc::new(Notify::new()));
    let state = fixture.run(&mut None, &mut link).await;
    assert!(matches!(state, Err(Error::Agent(reason)) if reason == MIXED));
    assert!(fixture.calls().contains("agent|read|"));
}
