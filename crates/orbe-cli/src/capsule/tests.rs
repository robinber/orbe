use super::*;
use crate::voice::{Port, tests::Server};
use crate::{Options, input::Lines, interact};
use orbe_core::storage::Storage;
use orbe_core::{Conversation, ThreadId, TurnId};
use orbe_storage::SqliteStore;
use serde_json::json;
use std::time::Duration;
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

struct Finder {
    _dir: tempfile::TempDir,
    cwd: std::path::PathBuf,
    directory: std::path::PathBuf,
    listener: UnixListener,
    options: Options,
}

impl Finder {
    fn new() -> Result<Self> {
        let dir = tempfile::tempdir()?;
        let home = dir.path().canonicalize()?;
        std::fs::create_dir(home.join("private"))?;
        let socket = home.join("private/server");
        Ok(Self {
            cwd: crate::app::workspace(&home)?,
            directory: home.join(".orbe"),
            listener: UnixListener::bind(&socket)?,
            options: Options {
                socket,
                resume: None,
                voice: true,
            },
            _dir: dir,
        })
    }

    async fn run(
        &self,
        verify: impl AsyncFnOnce(&Port, Sender<String>, watch::Receiver<bool>) -> Result<()>,
    ) -> Result<()> {
        let port = Port::default();
        let (lines, clicks) = Lines::new(None);
        let (switch, enabled) = watch::channel(false);
        timeout(Duration::from_secs(5), async {
            tokio::try_join!(
                interact(
                    &self.options,
                    &self.cwd,
                    &self.directory,
                    lines,
                    switch,
                    &port
                ),
                verify(&port, clicks, enabled)
            )
        })
        .await??;
        Ok(())
    }
}

#[tokio::test]
async fn background_work_announces_only_a_verified_reply_unless_replayed_first() -> Result<()> {
    for (history, notice, expected, replay_first) in [
        ("first", "Reply ready", "Tests passed.", false),
        ("first", "Reply ready", "Tests passed.", true),
        (
            "unrelated",
            "Ready",
            "No matching recent answer is available.",
            false,
        ),
    ] {
        let finder = Finder::new()?;
        finder
            .run(async |port, clicks, mut enabled| {
                let mut server =
                    Server::connect(&finder.listener, &finder.cwd, false, "on-request").await?;
                enabled.changed().await?;
                let state = &port.capsule;
                state.set_voice(Voice::Ready);
                let pending = crate::voice::tests::ask(port, "Run the tests");
                start_direct(&mut server, "first", false).await?;
                while state.label() != "Working" {
                    tokio::task::yield_now().await;
                }
                drop(pending);
                let status = crate::voice::tests::status(port).await?;
                assert!(status.message.contains("working"));
                state.set_voice(Voice::Speaking);
                server
                    .send(json!({"method":"item/agentMessage/delta",
                        "params":{"threadId":"session","turnId":"first","itemId":"i","delta":"Checking"}}))
                    .await?;
                server
                    .send(json!({"method":"turn/completed",
                        "params":{"threadId":"session","turn":{"id":"first","status":"completed"}}}))
                    .await?;
                server.answer(history, "Tests passed.").await?;
                while state.working.get() {
                    tokio::task::yield_now().await;
                }
                assert_eq!(state.label(), "Speaking");
                assert!(state.take_announcement().is_none());
                state.set_voice(Voice::Ready);
                assert_eq!(state.label(), notice);
                if !replay_first {
                    let announcement = state.take_announcement().map(|a| match a { Announcement::Reply(_, text) => text, Announcement::Report(_) => panic!("unexpected report") });
                    assert_eq!(announcement.as_deref(), (history == "first").then_some(expected));
                    assert!(state.take_announcement().is_none());
                }
                state.set_voice(Voice::Listening);
                let replay = crate::voice::tests::replay(port);
                server.answer(history, "Tests passed.").await?;
                assert_eq!(replay.await?.message, expected);
                if replay_first {
                    state.started(&state.matching_reply(expected).unwrap());
                }
                state.set_voice(Voice::Ready);
                assert_eq!(state.label(), "Ready");
                assert!(state.take_announcement().is_none());
                clicks.send("/detach".into()).await?;
                clicks.closed().await;
                Ok(())
            })
            .await?;
    }
    Ok(())
}

#[tokio::test]
async fn a_turn_joined_after_restart_stays_silent_and_can_be_replayed() -> Result<()> {
    let finder = Finder::new()?;
    let store = SqliteStore::open(&finder.directory).await?;
    let main = Conversation::new(ThreadId::new("session")?, finder.cwd.clone());
    let (session, request) = store.record_intent(&main).await?;
    store
        .acknowledge(&session, &request, &TurnId::new("second")?)
        .await?;
    finder
        .run(async |port, clicks, mut enabled| {
            let mut server =
                Server::connect(&finder.listener, &finder.cwd, true, "on-request").await?;
            server
                .reply(
                    "thread/turns/list",
                    json!({
                        "data":[{"id":"second","status":"inProgress","itemsView":"full","items":[]}],
                        "nextCursor":null
                    }),
                )
                .await?;
            enabled.changed().await?;
            port.capsule.set_voice(Voice::Ready);
            assert!(port.capsule.working.get());
            server
                .send(json!({"method":"item/completed","params":{
                    "threadId":"session","turnId":"second",
                    "item":{"id":"a","type":"agentMessage","text":"Done."}}}))
                .await?;
            server
                .send(json!({"method":"turn/completed",
                    "params":{"threadId":"session","turn":{"id":"second","status":"completed"}}}))
                .await?;
            server.answer("second", "Done.").await?;
            while port.capsule.working.get() {
                tokio::task::yield_now().await;
            }
            assert!(port.capsule.take_announcement().is_none());
            let replay = crate::voice::tests::replay(port);
            server.answer("second", "Done.").await?;
            assert_eq!(replay.await?.message, "Done.");
            clicks.send("/detach".into()).await?;
            clicks.closed().await;
            Ok(())
        })
        .await
}

#[tokio::test]
async fn finder_stays_open_after_a_failed_or_refused_request() -> Result<()> {
    let finder = Finder::new()?;
    finder
        .run(async |port, clicks, mut enabled| {
            let mut server =
                Server::connect(&finder.listener, &finder.cwd, false, "on-request").await?;
            enabled.changed().await?;
            port.capsule.set_voice(Voice::Ready);

            let refused = crate::voice::tests::ask(port, "Refuse this");
            let start = server.frame().await?;
            assert_eq!(start["method"], "turn/start");
            server
                .send(json!({"id":start["id"],"error":{"code":-32600,"message":"private"}}))
                .await?;
            assert_eq!(refused.await?.message, crate::controls::REFUSED);
            assert_eq!(port.capsule.label(), "Ready");

            let failed = crate::voice::tests::ask(port, "Fail this");
            start_direct(&mut server, "first", false).await?;
            server
                .send(json!({"method":"turn/completed",
                    "params":{"threadId":"session","turn":{"id":"first","status":"failed"}}}))
                .await?;
            assert!(failed.await?.message.contains("did not complete"));
            assert_eq!(port.capsule.label(), "Turn failed");
            assert!(port.capsule.take_announcement().is_none());

            let answer = crate::voice::tests::ask(port, "Try again");
            start_direct(&mut server, "second", false).await?;
            while port.capsule.label() != "Working" {
                tokio::task::yield_now().await;
            }
            server
                .send(json!({"method":"item/agentMessage/delta",
                    "params":{"threadId":"session","turnId":"second","itemId":"i","delta":"Done"}}))
                .await?;
            server
                .send(json!({"method":"turn/completed",
                    "params":{"threadId":"session","turn":{"id":"second","status":"completed"}}}))
                .await?;
            server.answer("second", "Done").await?;
            assert_eq!(answer.await?.message, "Done");
            let turn = port.capsule.matching_reply("Done").unwrap();
            assert_eq!(turn.as_str(), "second");
            port.capsule.started(&turn);
            assert!(port.capsule.take_announcement().is_none());
            clicks.send("/detach".into()).await?;
            clicks.closed().await;
            Ok(())
        })
        .await
}

#[tokio::test]
async fn finder_opens_after_a_turn_failed_while_it_was_closed() -> Result<()> {
    let finder = Finder::new()?;
    let store = SqliteStore::open(&finder.directory).await?;
    let main = Conversation::new(ThreadId::new("session")?, finder.cwd.clone());
    let (session, request) = store.record_intent(&main).await?;
    store
        .acknowledge(&session, &request, &TurnId::new("first")?)
        .await?;
    finder
        .run(async |port, clicks, mut enabled| {
            let mut server =
                Server::connect(&finder.listener, &finder.cwd, true, "on-request").await?;
            server
                .reply(
                    "thread/turns/list",
                    json!({"data":[{"id":"first","status":"failed","itemsView":"full","items":[]}],
                        "nextCursor":null}),
                )
                .await?;
            enabled.changed().await?;
            port.capsule.set_voice(Voice::Ready);
            assert_eq!(port.capsule.label(), "Turn failed");
            let _reply = crate::voice::tests::ask(port, "Try again");
            start_direct(&mut server, "second", true).await?;
            clicks.send("/detach".into()).await?;
            clicks.closed().await;
            Ok(())
        })
        .await
}

#[tokio::test]
async fn finder_releases_an_unconfirmed_send_only_on_a_click() -> Result<()> {
    let finder = Finder::new()?;
    let store = SqliteStore::open(&finder.directory).await?;
    let main = Conversation::new(ThreadId::new("session")?, finder.cwd.clone());
    let (_, request) = store.record_intent(&main).await?;
    finder
        .run(async |port, clicks, mut enabled| {
            let mut server =
                Server::connect(&finder.listener, &finder.cwd, true, "on-request").await?;
            server.answer("first", "Unrelated").await?;
            enabled.changed().await?;
            let card = review(&port.capsule, "could not confirm").await;
            assert_eq!(card.accept, Some("Release request"));
            assert_eq!(card.action(true), Some(format!("/abandon {request}")));
            assert_eq!(card.action(false), None);

            let blocked = crate::voice::tests::ask(port, "Do not send").await?;
            assert!(
                blocked.message.contains("unconfirmed")
                    && blocked.message.contains("No new request")
            );
            let pending = store.load(&finder.cwd).await?.unwrap().pending.unwrap();
            assert_eq!(pending.id, request);

            clicks.send(card.action(true).unwrap()).await?;
            server.answer("first", "Unrelated").await?;
            while port.capsule.review.borrow().is_some() {
                tokio::task::yield_now().await;
            }
            let _reply = crate::voice::tests::ask(port, "Next request");
            start_direct(&mut server, "second", true).await?;
            clicks.send("/detach".into()).await?;
            clicks.closed().await;
            Ok(())
        })
        .await?;
    let pending = store.load(&finder.cwd).await?.unwrap().pending.unwrap();
    assert_ne!(pending.id, request);
    assert_eq!(pending.turn, Some(TurnId::new("second")?));
    Ok(())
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

async fn start_direct(server: &mut Server, turn: &str, resume: bool) -> Result<()> {
    let start = server.frame().await?;
    assert_eq!(start["method"], "turn/start");
    let params = &start["params"];
    for key in ["cwd", "approvalPolicy", "sandboxPolicy"] {
        assert!(params.get(key).is_none());
    }
    if resume {
        assert!(
            params["additionalContext"]["orbe"]["value"]
                .as_str()
                .is_some_and(|s| s.contains("request_permissions"))
        );
    }
    server
        .send(json!({"id":start["id"],"result":{"turn":{"id":turn}}}))
        .await
}

async fn reject_escalations(server: &mut Server, turn: &str, cwd: &Path) -> Result<()> {
    for (id, method) in [
        (12, "item/commandExecution/requestApproval"),
        (13, "item/fileChange/requestApproval"),
    ] {
        server
            .send(json!({"method":method,"id":id,
            "params":{"threadId":"session","turnId":turn,"itemId":"command",
                "kind":"command","environmentId":"local","cwd":cwd,"command":"run",
                "availableDecisions":["accept","decline","cancel"]}}))
            .await?;
        assert_eq!(
            server.frame().await?,
            json!({"id":id,"result":{"decision":"decline"}})
        );
    }
    Ok(())
}

async fn decline_replacement(state: &State, clicks: &Sender<String>, card: &Review) -> Result<()> {
    let revised = loop {
        let current = review(state, "Fix the calculation").await;
        if current.id != card.id {
            break current;
        }
        tokio::task::yield_now().await;
    };
    assert!(revised.title.contains("changed"));
    clicks.send(card.action(true).unwrap()).await?;
    clicks.send(revised.action(false).unwrap()).await?;
    Ok(())
}

#[tokio::test]
async fn finder_keeps_the_spoken_answer_after_a_project_write_decision() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let home = dir.path().canonicalize()?;
    let cwd = crate::app::workspace(&home)?;
    let directory = home.join(".orbe");
    let project = home.join("Atlas");
    std::fs::create_dir(&project)?;
    std::fs::create_dir(home.join("private"))?;
    let socket = home.join("private/server");
    let listener = UnixListener::bind(&socket)?;
    let options = Options {
        socket,
        resume: None,
        voice: true,
    };
    for (turn, accept, replace) in [
        ("first", true, false),
        ("second", false, false),
        ("third", true, true),
    ] {
        let resume = turn != "first";
        let port = Port::default();
        let (lines, clicks) = Lines::new(None);
        let (switch, mut enabled) = watch::channel(false);
        let verify = async {
            let mut server = Server::connect(&listener, &cwd, resume, "on-request").await?;
            if resume {
                server.answer("first", "Tests passed.").await?;
            }
            enabled.changed().await?;
            let mut reply = crate::voice::tests::ask(&port, "Fix the Atlas test");
            start_direct(&mut server, turn, resume).await?;
            let permissions = json!({"fileSystem":{"write":[project],
                "entries":[{"path":{"type":"path","path":project},"access":"write"}]}});
            let request = json!({"method":"item/permissions/requestApproval","id":9,
                "params":{"threadId":"session","turnId":turn,"itemId":"permission","environmentId":"local",
                    "cwd":cwd,"reason":"Fix the calculation","permissions":permissions}});
            server.send(request.clone()).await?;
            let card = review(&port.capsule, "Fix the calculation").await;
            assert!(card.details.contains(project.to_str().unwrap()));
            assert!(card.details.contains("this turn"));
            assert_eq!(card.accept, Some("Allow for this turn"));
            assert_eq!(
                reply.try_recv(),
                Err(tokio::sync::oneshot::error::TryRecvError::Empty)
            );
            if replace {
                std::fs::rename(&project, home.join("previous"))?;
                std::fs::create_dir(&project)?;
            }
            clicks.send(card.action(accept).unwrap()).await?;
            if replace {
                decline_replacement(&port.capsule, &clicks, &card).await?;
            }
            let response = server.frame().await?;
            let expected = if accept && !replace {
                permissions
            } else {
                json!({})
            };
            assert_eq!(
                response,
                json!({"id":9,"result":{"permissions":expected,"scope":"turn"}})
            );
            let mut repeated = request;
            repeated["id"] = json!(10);
            server.send(repeated).await?;
            assert_eq!(
                server.frame().await?,
                json!({"id":10,"result":{"permissions":{},"scope":"turn"}})
            );
            reject_escalations(&mut server, turn, &cwd).await?;
            server
                .send(json!({"method":"item/agentMessage/delta",
                "params":{"threadId":"session","turnId":turn,"itemId":"answer","delta":"Done"}}))
                .await?;
            server
                .send(json!({"method":"turn/completed",
                "params":{"threadId":"session","turn":{"id":turn,"status":"completed"}}}))
                .await?;
            let summary = if accept && !replace {
                "Tests passed."
            } else {
                "No edits."
            };
            server.answer(turn, summary).await?;
            assert_eq!(reply.await?.message, summary);
            clicks.send("/detach".into()).await?;
            clicks.closed().await;
            Result::Ok(())
        };
        timeout(Duration::from_secs(5), async {
            tokio::try_join!(
                interact(&options, &cwd, &directory, lines, switch, &port),
                verify
            )
        })
        .await??;
    }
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

#[test]
fn web_sources_follow_the_announced_turn_and_failed_speech_preserves_a_newer_reply() -> Result<()> {
    let state = State::default();
    let turn = TurnId::new("current")?;
    state.set_voice(Voice::Ready);
    let source = || Citation {
        title: "example.org".into(),
        url: crate::voice::search::HttpsUrl::parse("https://example.org/news").unwrap(),
    };
    state.set_voice(Voice::Thinking);
    state.show_web(Some(Display::Found(crate::voice::search::Page {
        answer: "First answer.".into(),
        sources: vec![Citation {
            title: "previous.org".into(),
            url: crate::voice::search::HttpsUrl::parse("https://previous.org").unwrap(),
        }],
        suggestions: Vec::new(),
    })));
    state.show_codex_source(&turn, source());
    state.reply_ready(Some((turn.clone(), "Press release.".into())));
    assert!(state.take_announcement().is_none());
    state.set_voice(Voice::Speaking);
    assert_eq!(state.displayed_web().unwrap().label(), "previous.org");
    state.set_voice(Voice::Ready);
    let deferred = state.take_announcement().unwrap();
    assert_eq!(state.displayed_web().unwrap().label(), "example.org");
    state.defer(deferred);
    state.show_web(Some(Display::Pending));
    assert!(!state.has_announcement());
    assert!(state.take_announcement().is_none());
    assert!(matches!(
        state.displayed_web().as_deref(),
        Some(Display::Pending)
    ));
    state.show_web(Some(Display::Failed("Search unavailable")));
    assert!(state.has_announcement());
    assert_eq!(state.take_announcement().unwrap().turn(), &turn);
    assert_eq!(state.displayed_web().unwrap().label(), "example.org");
    state.read_failed();
    assert_eq!(state.label(), "Reply ready");
    state.reply_ready(Some((turn.clone(), "New answer.".into())));
    state.read_failed();
    assert_eq!(
        state.take_announcement(),
        Some(Announcement::Reply(turn, "New answer.".into()))
    );
    Ok(())
}

#[tokio::test]
async fn a_wake_receipt_invalidates_an_already_queued_release_click() -> Result<()> {
    let finder = Finder::new()?;
    let store = SqliteStore::open(&finder.directory).await?;
    let main = Conversation::new(ThreadId::new("session")?, finder.cwd.clone());
    let (_, request) = store.record_intent(&main).await?;
    finder
        .run(async |port, clicks, mut enabled| {
            let mut server =
                Server::connect(&finder.listener, &finder.cwd, true, "on-request").await?;
            server.answer("other", "Unrelated").await?;
            enabled.changed().await?;
            let card = review(&port.capsule, "could not confirm").await;
            port.wake.notify_one();
            let lookup = server.frame().await?;
            assert_eq!(lookup["method"], "thread/turns/list");
            clicks.send(card.action(true).unwrap()).await?;
            server
                .send(json!({"id":lookup["id"], "result":{
                    "data":[{"id":"recovered", "status":"completed","itemsView":"full","items":[
                        {"type":"userMessage","clientId":request.as_str()},
                        {"type":"agentMessage","text":"Complete."}
                    ]}], "nextCursor":null
                }}))
                .await?;
            while port.capsule.review.borrow().is_some() {
                tokio::task::yield_now().await;
            }
            let status = crate::voice::tests::status(port).await?;
            assert!(status.message.contains("idle"));
            clicks.send("/detach".into()).await?;
            clicks.closed().await;
            Ok(())
        })
        .await?;
    let saved = store.load(&finder.cwd).await?.unwrap();
    assert_eq!(saved.last_displayed, Some(TurnId::new("recovered")?));
    assert_eq!(saved.pending, None);
    Ok(())
}

#[tokio::test]
async fn restores_one_older_voice_reply_beyond_the_latest_page_without_speaking_or_resending()
-> Result<()> {
    let finder = Finder::new()?;
    let store = SqliteStore::open(&finder.directory).await?;
    let main = Conversation::new(ThreadId::new("session")?, finder.cwd.clone());
    let (session, request) = store.for_dispatch(false).record_intent(&main).await?;
    let old = TurnId::new("older")?;
    store.acknowledge(&session, &request, &old).await?;
    store.finish_displayed(&session, &request, &old).await?;
    let (_, newer) = store.record_intent(&main).await?;
    let current = TurnId::new("first")?;
    store.acknowledge(&session, &newer, &current).await?;
    store.finish_displayed(&session, &newer, &current).await?;
    finder.run(async |port, clicks, mut enabled| {
        let mut server = Server::connect(&finder.listener, &finder.cwd, true, "on-request").await?;
        let page: Vec<_> = (0..8).map(|id| json!({"id":format!("later-{id}"),"status":"completed","itemsView":"full","items":[
            {"type":"agentMessage","text":"Wrong reply."}
        ]})).collect();
        server.reply("thread/turns/list", json!({"data":page,"nextCursor":"older-page"})).await?;
        let next = server.frame().await?;
        assert_eq!(next["method"], "thread/turns/list");
        assert_eq!(next["params"]["threadId"], "session");
        assert_eq!(next["params"]["limit"], 8);
        assert_eq!(next["params"]["cursor"], "older-page");
        server.send(json!({"id":next["id"],"result":{"data":[{"id":"older","status":"completed","itemsView":"full","items":[
            {"type":"agentMessage","text":"Earlier reply."}
        ]}],"nextCursor":null}})).await?;
        enabled.changed().await?;
        let state = &port.capsule;
        state.set_voice(Voice::Ready);
        assert_eq!(state.label(), "Reply ready");
        assert_eq!(&**state.summary.borrow(), "1 reply pending");
        assert!(state.take_announcement().is_none());
        let reply = crate::voice::tests::replay(port);
        server.answer("first", "Latest.").await?;
        assert_eq!(reply.await?.message, "Latest.");
        clicks.send("/detach".into()).await?;
        clicks.closed().await;
        Ok(())
    }).await?;
    assert_eq!(store.work(&session).await?.replies, [old]);
    assert_eq!(
        store.load(&finder.cwd).await?.unwrap().last_displayed,
        Some(current)
    );
    Ok(())
}

#[tokio::test]
async fn incomplete_or_ambiguous_evidence_blocks_work_without_offering_release() -> Result<()> {
    for confirmed in [true, false] {
        let finder = Finder::new()?;
        let store = SqliteStore::open(&finder.directory).await?;
        let main = Conversation::new(ThreadId::new("session")?, finder.cwd.clone());
        let (session, request) = store.record_intent(&main).await?;
        if confirmed {
            store
                .acknowledge(&session, &request, &TurnId::new("missing")?)
                .await?;
        }
        finder
            .run(async |port, clicks, mut enabled| {
                let mut server =
                    Server::connect(&finder.listener, &finder.cwd, true, "on-request").await?;
                let entry = json!({"id":"other","status":"completed","itemsView":"full","items":[
                    {"type":"userMessage","clientId":request.as_str()}
                ]});
                server
                    .reply(
                        "thread/turns/list",
                        json!({"data":[entry,entry],"nextCursor":null}),
                    )
                    .await?;
                enabled.changed().await?;
                port.capsule.set_voice(Voice::Ready);
                assert_eq!(port.capsule.label(), "Check history");
                assert!(port.capsule.review.borrow().is_none());
                let response = crate::voice::tests::ask(port, "Another job").await?;
                assert!(response.message.contains("No new request was sent"));
                clicks.send("/detach".into()).await?;
                clicks.closed().await;
                Ok(())
            })
            .await?;
        assert_eq!(
            store.load(&finder.cwd).await?.unwrap().pending.unwrap().id,
            request
        );
    }
    Ok(())
}

impl State {
    pub(crate) fn accept_click(&self) -> Option<String> {
        self.review.borrow().as_ref()?.action(true)
    }

    pub(crate) fn mock_decision(&self, pending: bool) {
        self.review.replace(pending.then(|| {
            Rc::new(Review {
                kind: Kind::Decision,
                ..Review::unconfirmed("review")
            })
        }));
    }
}

#[test]
fn announcement_identity_is_independent_of_text_and_restored_results_stay_silent() -> Result<()> {
    let a = TurnId::new("one")?;
    let b = TurnId::new("two")?;
    let audit = TurnId::new("audit")?;
    let work = orbe_storage::Work {
        replies: vec![a.clone(), b.clone(), audit.clone()],
        ..Default::default()
    };
    let state = State::default();
    state.set_voice(Voice::Ready);
    state.watch_report(audit.clone());
    for id in [&a, &b, &a] {
        state.reply_ready(Some((id.clone(), "Same answer".into())));
    }
    state.show_work(&work);
    state.show_work(&work);
    state.mock_decision(true);
    assert!(state.take_announcement().is_none());
    state.mock_decision(false);
    assert_eq!(state.take_announcement().unwrap().turn(), &a);
    state.started(&a);
    assert_eq!(state.take_announcement().unwrap().turn(), &b);
    state.started(&b);
    assert_eq!(state.take_announcement(), Some(Announcement::Report(audit)));
    state.show_work(&work);
    assert!(state.take_announcement().is_none());

    let restored = State::default();
    restored.set_voice(Voice::Ready);
    restored.show_work(&work);
    assert!(restored.summary.borrow().contains("3 replies pending"));
    assert!(restored.take_announcement().is_none());
    Ok(())
}

#[test]
fn pending_click_is_retained_while_channel_is_full_and_detach_preempts() {
    let (tx, mut rx) = mpsc::channel(1);
    tx.try_send("occupied".into()).unwrap();
    let mut pending = None;

    assert_eq!(
        dispatch_action(&tx, &mut pending, Some("/voice on".into())),
        Dispatch::Continue
    );
    assert_eq!(pending.as_deref(), Some("/voice on"));

    assert_eq!(
        dispatch_action(&tx, &mut pending, Some("/detach".into())),
        Dispatch::Stop
    );

    assert_eq!(rx.try_recv().as_deref(), Ok("occupied"));
    assert_eq!(
        dispatch_action(&tx, &mut pending, None),
        Dispatch::Sent { retry: true }
    );
    assert!(pending.is_none());
    assert_eq!(rx.try_recv().as_deref(), Ok("/voice on"));

    drop(rx);
    assert_eq!(
        dispatch_action(&tx, &mut pending, Some("/approve 1".into())),
        Dispatch::Stop
    );
}

#[test]
fn dismissing_codex_source_does_not_suppress_flash_search_announcement() {
    let state = State::default();
    let codex = Citation {
        title: "example.org".into(),
        url: crate::voice::search::HttpsUrl::parse("https://example.org").unwrap(),
    };
    state.show_web(Some(Display::Codex(codex)));
    let displayed = state.displayed_web().unwrap();
    state.dismiss_web(&displayed);
    assert!(state.displayed_web().is_none());
    assert!(!state.take_web_dismissed());

    state.show_web(Some(Display::Found(crate::voice::search::Page {
        answer: "Réponse.".into(),
        sources: Vec::new(),
        suggestions: Vec::new(),
    })));
    let displayed = state.displayed_web().unwrap();
    state.dismiss_web(&displayed);
    assert!(state.take_web_dismissed());
}

#[tokio::test]
async fn finder_abandon_restores_late_completed_or_failed_receipt() -> Result<()> {
    for (status, expected_label) in [("failed", "Turn failed"), ("completed", "Reply ready")] {
        let finder = Finder::new()?;
        let store = SqliteStore::open(&finder.directory).await?;
        let main = Conversation::new(ThreadId::new("session")?, finder.cwd.clone());
        let (_, request) = store.for_dispatch(false).record_intent(&main).await?;
        finder
            .run(async |port, clicks, mut enabled| {
                let mut server =
                    Server::connect(&finder.listener, &finder.cwd, true, "on-request").await?;
                server.answer("other", "Unrelated").await?;
                enabled.changed().await?;
                port.capsule.set_voice(Voice::Ready);
                let card = review(&port.capsule, "could not confirm").await;
                clicks.send(card.action(true).unwrap()).await?;
                let lookup = server.frame().await?;
                assert_eq!(lookup["method"], "thread/turns/list");
                server
                    .send(json!({"id": lookup["id"], "result": {
                        "data": [{
                            "id": "late",
                            "status": status,
                            "itemsView": "full",
                            "items": [
                                {"type": "userMessage", "clientId": request.as_str()},
                                {"type": "agentMessage", "text": "Late reply."}
                            ]
                        }],
                        "nextCursor": null
                    }}))
                    .await?;
                if status == "completed" {
                    server.answer("late", "Late reply.").await?;
                }
                while port.capsule.review.borrow().is_some() {
                    tokio::task::yield_now().await;
                }
                assert_eq!(port.capsule.label(), expected_label);
                clicks.send("/detach".into()).await?;
                clicks.closed().await;
                Ok(())
            })
            .await?;
        let saved = store.load(&finder.cwd).await?.unwrap();
        assert_eq!(saved.pending, None);
        assert_eq!(saved.last_displayed, Some(TurnId::new("late")?));
    }
    Ok(())
}

#[test]
fn retry_clears_the_previous_voice_failure() {
    let state = State::default();
    state.set_voice(Voice::Ready);
    state.set_voice(Voice::Listening);
    state.set_voice(Voice::Thinking);
    state.voice_failed();
    state.set_voice(Voice::Ready);
    assert_eq!(state.label_for_test(), "Voice failed");
    state.failed("audio device disconnected or buffer overrun".into());
    assert_eq!(state.label_for_test(), "Voice off");
    state.set_voice(Voice::Starting);
    state.set_voice(Voice::Ready);
    assert!(state.ready_for_notice());
    assert_eq!(state.label_for_test(), "Ready");
}

#[test]
fn retry_preserves_an_unread_reply() {
    let state = State::default();
    state.failed("speaker unavailable".into());
    state.reply_ready(None);
    state.set_voice(Voice::Starting);
    state.set_voice(Voice::Ready);
    assert_eq!(state.label_for_test(), "Reply ready");
}

#[test]
fn reconnect_holds_private_replies_until_the_original_devices_return() -> Result<()> {
    let state = State::default();
    state.set_voice(Voice::Ready);
    state.voice_failed();
    state.reconnecting();
    assert_eq!(state.label_for_test(), "Reconnecting audio");
    assert!(state.error.borrow().is_some());
    let turn = TurnId::new("waiting")?;
    state.reply_ready(Some((turn.clone(), "Done".into())));
    assert!(!state.can_announce());
    assert!(state.take_announcement().is_none());
    state.set_voice(Voice::Ready);
    assert!(state.error.borrow().is_none());
    assert_eq!(state.label_for_test(), "Reply ready");
    assert_eq!(
        state.take_announcement(),
        Some(Announcement::Reply(turn, "Done".into()))
    );
    assert!(state.take_announcement().is_none());
    Ok(())
}
