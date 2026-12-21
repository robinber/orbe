use super::*;
use crate::voice::{Port, tests::Server};
use crate::{Options, input::Lines, interact};
use serde_json::json;
use tokio::net::UnixListener;
use tokio::sync::{mpsc, watch};
use tokio::time::timeout;

#[test]
fn the_meter_tracks_microphone_samples_and_resets_on_release() {
    let state = State::default();
    state.set_voice(Voice::Listening);
    state.meter(&[0; 320]);
    assert!(state.level.get().abs() < f64::EPSILON);
    state.meter(&[i16::MIN]);
    assert!((state.level.get() - 1.0).abs() < f64::EPSILON);
    state.meter(&[0]);
    assert!(state.level.get() < 1.0);
    state.set_voice(Voice::Thinking);
    assert!(state.level.get().abs() < f64::EPSILON);
    assert_eq!(state.label(), "Thinking");
    state.working.set(true);
    assert_eq!(state.label(), "Working");
    state.set_voice(Voice::Speaking);
    assert_eq!(state.label(), "Speaking");
}

async fn review(state: &State, expected: &str) -> Rc<Review> {
    loop {
        if let Some(card) = state.review.borrow().as_ref()
            && card.details.contains(expected)
        {
            return card.clone();
        }
        tokio::task::yield_now().await;
    }
}

async fn stop_then_retry(
    server: &mut Server,
    state: &State,
    clicks: &Sender<String>,
    card: &Rc<Review>,
) -> Result<()> {
    clicks.send(card.action(false).unwrap()).await?;
    let stop = server.frame().await?;
    assert_eq!(stop["method"], "turn/interrupt");
    server
        .send(json!({"id":stop["id"], "error":{"message":"refused"}}))
        .await?;
    // A round trip through the client serializes observation after the rejection.
    clicks.send("/history".into()).await?;
    server
        .reply("thread/turns/list", json!({"data":[]}))
        .await?;
    let retry = state.review.borrow().clone().unwrap();
    assert!(state.needs_refresh(Some(card), None));
    assert_eq!(retry.id, card.id);
    assert_eq!(retry.details, card.details);
    assert!(retry.title.contains("rejected"));
    clicks.send(retry.action(false).unwrap()).await?;
    server.reply("turn/interrupt", json!({})).await?;
    clicks.send("/history".into()).await?;
    server
        .reply("thread/turns/list", json!({"data":[]}))
        .await?;
    // No new presentation after an accepted stop. The panel stays locked.
    assert!(!state.needs_refresh(Some(&retry), None));
    Ok(())
}

async fn decline_assignment(
    server: &mut Server,
    state: &State,
    clicks: &Sender<String>,
    cwd: &Path,
) -> Result<()> {
    let assignment = "Review 'a\u{200b}.txt' and \"a.txt\".\nCheck \\n literally.";
    server
        .send(json!({"method":"item/tool/call","id":4,
            "params":{"threadId":"session","turnId":"first","namespace":null,
                "tool":"orbe_orca","callId":"call",
                "arguments":{"action":"start","assignment":assignment}}}))
        .await?;
    let proposed = review(state, "New Orca chat").await;
    assert!(
        proposed
            .details
            .ends_with("Review 'a\\u{200b}.txt' and \"a.txt\".\nCheck \\\\n literally.")
    );
    assert!(proposed.details.contains("New Orca chat"));
    assert!(proposed.details.contains("Orca host local"));
    assert!(proposed.details.contains("own permissions"));
    assert!(proposed.details.contains(cwd.to_str().unwrap()));
    clicks.send(proposed.action(false).unwrap()).await?;
    let refusal = server.frame().await?;
    assert_eq!(refusal["id"], 4);
    assert_eq!(refusal["result"]["success"], false);
    assert!(
        refusal["result"]["contentItems"][0]["text"]
            .as_str()
            .unwrap()
            .contains("declined")
    );
    Ok(())
}

#[tokio::test]
async fn each_card_targets_only_the_displayed_command_or_assignment() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let cwd = dir.path().canonicalize()?;
    let directory = cwd.join("data");
    let socket = cwd.join("socket");
    let listener = UnixListener::bind(&socket)?;
    let options = Options {
        socket,
        resume: None,
        voice: true,
    };
    let port = Port::default();
    let (typed, input) = mpsc::channel(1);
    let (lines, clicks) = Lines::new(Some(input));
    let (switch, mut enabled) = watch::channel(false);
    let verify = async {
        let mut server = Server::open(&listener, &cwd, false).await?;
        enabled.changed().await?;
        typed.send("Work".into()).await?;
        server
            .reply("turn/start", json!({"turn":{"id":"first"}}))
            .await?;
        let command = |id: u8, text: &str| {
            json!({
                "method":"item/commandExecution/requestApproval","id":id,
                "params":{"threadId":"session","turnId":"first","itemId":"command",
                    "kind":"command","environmentId":"local","cwd":cwd,"command":text,
                    "availableDecisions":["accept","decline"]}
            })
        };
        let large = format!("{} tail", "x".repeat(8192));
        server.send(command(1, &large)).await?;
        let first = review(&port.capsule, "tail").await;
        assert!(first.details.contains(&large));
        assert!(first.details.contains(cwd.to_str().unwrap()));
        assert!(first.details.contains("outside"));
        server.send(command(2, "second")).await?;
        server
            .send(json!({"method":"serverRequest/resolved",
            "params":{"threadId":"session","requestId":1}}))
            .await?;
        let next = review(&port.capsule, "second").await;
        assert_ne!(first.id, next.id);
        // An event from a disappearing panel and a second click both fail closed.
        clicks.send(first.action(true).unwrap()).await?;
        clicks.send(next.action(true).unwrap()).await?;
        clicks.send(next.action(false).unwrap()).await?;
        assert_eq!(
            server.frame().await?,
            json!({"id":2,"result":{"decision":"accept"}})
        );

        decline_assignment(&mut server, &port.capsule, &clicks, &cwd).await?;
        server.send(command(3, "unsafe\ncommand")).await?;
        let unsupported = review(&port.capsule, "unavailable").await;
        assert!(unsupported.action(true).is_none());
        assert!(
            unsupported
                .action(false)
                .unwrap()
                .starts_with("/interrupt ")
        );
        assert!(unsupported.details.contains("unsafe\\ncommand"));
        stop_then_retry(&mut server, &port.capsule, &clicks, &unsupported).await?;
        server
            .send(json!({"method":"turn/completed",
            "params":{"threadId":"session","turn":{"id":"first","status":"interrupted"}}}))
            .await?;
        while port.capsule.review.borrow().is_some() {
            tokio::task::yield_now().await;
        }
        typed.send("/detach".into()).await?;
        typed.closed().await;
        Result::Ok(())
    };
    timeout(Duration::from_secs(5), async {
        tokio::try_join!(
            interact(&options, &cwd, &directory, lines, switch, &port),
            verify
        )
    })
    .await??;
    Ok(())
}

#[tokio::test]
async fn finder_keeps_controls_open_without_stdin_and_cli_preserves_eof() -> Result<()> {
    use futures_util::FutureExt;
    let (mut finder, buttons) = Lines::new(None);
    assert!(finder.recv().now_or_never().is_none());
    buttons.send("/voice on".into()).await?;
    assert_eq!(finder.recv().await.as_deref(), Some("/voice on"));
    let (input, lines) = mpsc::channel(1);
    let (mut cli, _buttons) = Lines::new(Some(lines));
    drop(input);
    assert_eq!(cli.recv().now_or_never(), Some(None));
    Ok(())
}
